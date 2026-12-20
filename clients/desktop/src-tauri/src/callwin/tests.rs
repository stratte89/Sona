//! Which window shows the call: every edge of the plan, and where a pop-out opens.

use super::plan::*;

fn pop_out(p: &mut Plan, in_call: bool) -> Result<Vec<Act>, &'static str> {
    p.step(Input::PopOut {
        in_call,
        title: "alice — Sona".into(),
        since_ms: Some(1_000.0),
        pick: Some("peer:screen".into()),
        now_ms: 10_000,
    })
}

fn owner(acts: &[Act]) -> Option<&str> {
    acts.iter().find_map(|a| match a {
        Act::Owner(l) => Some(l.as_str()),
        _ => None,
    })
}

fn told(acts: &[Act]) -> Option<(&str, bool, Option<&str>)> {
    acts.iter().find_map(|a| match a {
        Act::Tell { at, ended, pick } => Some((at.as_str(), *ended, pick.as_deref())),
        _ => None,
    })
}

fn has(acts: &[Act], want: &Act) -> bool {
    acts.contains(want)
}

#[test]
fn labels_round_trip_and_nothing_else_is_a_pop_out() {
    assert_eq!(out_label(3), "call-3");
    assert_eq!(out_gen("call-3"), Some(3));
    for not in [
        "main", "call-", "call-0", "call-03", "call-x", "call-1x", "xcall-1", "",
    ] {
        assert_eq!(out_gen(not), None, "{not}");
    }
}

#[test]
fn pop_out_gives_the_stage_first_then_opens_then_tells() {
    let mut p = Plan::default();
    let acts = pop_out(&mut p, true).unwrap();
    assert_eq!(
        acts,
        vec![
            Act::Owner("call-1".into()),
            Act::Open {
                label: "call-1".into(),
                title: "alice — Sona".into()
            },
            Act::Tell {
                at: "call-1".into(),
                ended: false,
                pick: Some("peer:screen".into())
            },
        ]
    );
    assert_eq!(p.owner(), "call-1");
    let out = p.out().unwrap();
    assert_eq!(out.since_ms, Some(1_000.0));
    assert!(!out.bound);
}

#[test]
fn no_call_no_pop_out() {
    let mut p = Plan::default();
    assert!(pop_out(&mut p, false).is_err());
    assert_eq!(p.owner(), MAIN);
    assert!(p.out().is_none());
}

#[test]
fn a_second_request_focuses_the_window_there_is() {
    let mut p = Plan::default();
    pop_out(&mut p, true).unwrap();
    assert_eq!(
        pop_out(&mut p, true).unwrap(),
        vec![Act::Focus("call-1".into())]
    );
    // Even one that arrives as the call ends: there is a window, so it is shown.
    assert_eq!(
        pop_out(&mut p, false).unwrap(),
        vec![Act::Focus("call-1".into())]
    );
    assert_eq!(p.owner(), "call-1");
}

#[test]
fn back_to_main_closes_the_window_and_raises_main_with_the_pick() {
    let mut p = Plan::default();
    pop_out(&mut p, true).unwrap();
    p.step(Input::Note {
        label: "call-1".into(),
        pick: Some("self:camera".into()),
    })
    .unwrap();
    let acts = p
        .step(Input::PopIn {
            from: "call-1".into(),
            pick: None,
        })
        .unwrap();
    assert_eq!(owner(&acts), Some(MAIN));
    assert_eq!(
        acts[0],
        Act::Owner(MAIN.into()),
        "the stage moves before anything else"
    );
    assert!(has(&acts, &Act::Close("call-1".into())));
    assert_eq!(told(&acts), Some((MAIN, false, Some("self:camera"))));
    assert!(has(&acts, &Act::RaiseMain));
    assert_eq!(p.owner(), MAIN);
    // The main window's "bring back" does the same.
    pop_out(&mut p, true).unwrap();
    let acts = p
        .step(Input::PopIn {
            from: MAIN.into(),
            pick: Some("peer:camera".into()),
        })
        .unwrap();
    assert!(has(&acts, &Act::Close("call-2".into())));
    assert_eq!(told(&acts), Some((MAIN, false, Some("peer:camera"))));
}

#[test]
fn the_close_box_is_not_a_hang_up() {
    let mut p = Plan::default();
    pop_out(&mut p, true).unwrap();
    let acts = p.step(Input::Closed { gen: 1 }).unwrap();
    // The window is already gone: nothing to close, the call back home, main raised,
    // and nothing says the call ended.
    assert!(!acts.iter().any(|a| matches!(a, Act::Close(_))));
    assert_eq!(told(&acts), Some((MAIN, false, Some("peer:screen"))));
    assert!(has(&acts, &Act::RaiseMain));
    assert_eq!(p.owner(), MAIN);
}

#[test]
fn a_window_we_closed_reporting_its_end_changes_nothing() {
    let mut p = Plan::default();
    pop_out(&mut p, true).unwrap();
    p.step(Input::PopIn {
        from: "call-1".into(),
        pick: None,
    })
    .unwrap();
    assert!(p.step(Input::Closed { gen: 1 }).unwrap().is_empty());
    // Popped out again: the late end of the first window leaves the second alone.
    pop_out(&mut p, true).unwrap();
    assert!(p.step(Input::Closed { gen: 1 }).unwrap().is_empty());
    assert_eq!(p.owner(), "call-2");
}

#[test]
fn a_crashed_window_gives_the_call_back() {
    let mut p = Plan::default();
    pop_out(&mut p, true).unwrap();
    let acts = p.step(Input::Crashed { gen: 1 }).unwrap();
    assert_eq!(acts[0], Act::Owner(MAIN.into()));
    assert!(has(&acts, &Act::Close("call-1".into())));
    assert_eq!(told(&acts).map(|t| (t.0, t.1)), Some((MAIN, false)));
    // A stale one is only closed.
    assert_eq!(
        p.step(Input::Crashed { gen: 7 }).unwrap(),
        vec![Act::Close("call-7".into())]
    );
}

#[test]
fn a_page_that_never_starts_is_given_up_on() {
    let mut p = Plan::default();
    pop_out(&mut p, true).unwrap();
    assert!(p
        .step(Input::Tick {
            now_ms: 10_000 + BIND_DEADLINE_MS - 1
        })
        .unwrap()
        .is_empty());
    let acts = p
        .step(Input::Tick {
            now_ms: 10_000 + BIND_DEADLINE_MS,
        })
        .unwrap();
    assert_eq!(owner(&acts), Some(MAIN));
    assert!(has(&acts, &Act::Close("call-1".into())));
}

#[test]
fn a_page_that_bound_is_never_timed_out() {
    let mut p = Plan::default();
    pop_out(&mut p, true).unwrap();
    // Only the pop-out's own binding counts.
    p.step(Input::Bound { label: MAIN.into() }).unwrap();
    assert!(!p.out().unwrap().bound);
    p.step(Input::Bound {
        label: "call-1".into(),
    })
    .unwrap();
    assert!(p
        .step(Input::Tick {
            now_ms: 10_000 + 10 * BIND_DEADLINE_MS
        })
        .unwrap()
        .is_empty());
    assert_eq!(p.owner(), "call-1");
}

#[test]
fn the_call_ending_closes_the_window_and_says_it_ended() {
    let mut p = Plan::default();
    pop_out(&mut p, true).unwrap();
    let acts = p.step(Input::CallOver).unwrap();
    assert_eq!(acts[0], Act::Owner(MAIN.into()));
    assert!(has(&acts, &Act::Close("call-1".into())));
    assert_eq!(told(&acts).map(|t| (t.0, t.1)), Some((MAIN, true)));
    // The call ended: the main window is not pulled in front of what the user is doing.
    assert!(!has(&acts, &Act::RaiseMain));
    // Said again (both pages, the watchdog): nothing more happens.
    assert!(p.step(Input::CallOver).unwrap().is_empty());
}

#[test]
fn a_lock_is_the_call_over() {
    // The lock hangs the call up; what reaches the plan is the call being over, from the
    // page or the watchdog — and nothing is left open.
    let mut p = Plan::default();
    pop_out(&mut p, true).unwrap();
    let acts = p.step(Input::CallOver).unwrap();
    assert!(has(&acts, &Act::Close("call-1".into())));
    assert!(p.out().is_none());
    assert_eq!(p.owner(), MAIN);
}

#[test]
fn notes_from_a_window_that_does_not_show_the_call_are_ignored() {
    let mut p = Plan::default();
    pop_out(&mut p, true).unwrap();
    p.step(Input::Note {
        label: MAIN.into(),
        pick: Some("self:screen".into()),
    })
    .unwrap();
    p.step(Input::Note {
        label: "call-9".into(),
        pick: Some("self:screen".into()),
    })
    .unwrap();
    assert_eq!(p.out().unwrap().pick.as_deref(), Some("peer:screen"));
}

#[test]
fn a_stale_window_asking_to_go_back_is_just_closed() {
    let mut p = Plan::default();
    pop_out(&mut p, true).unwrap();
    let acts = p
        .step(Input::PopIn {
            from: "call-5".into(),
            pick: None,
        })
        .unwrap();
    assert_eq!(acts, vec![Act::Close("call-5".into())]);
    assert_eq!(p.owner(), "call-1");
    // Nothing out, main asking: nothing to do.
    let mut q = Plan::default();
    assert!(q
        .step(Input::PopIn {
            from: MAIN.into(),
            pick: None
        })
        .unwrap()
        .is_empty());
}

#[test]
fn the_next_call_starts_in_the_main_window_and_a_new_label() {
    let mut p = Plan::default();
    pop_out(&mut p, true).unwrap();
    p.step(Input::CallOver).unwrap();
    assert_eq!(
        p.owner(),
        MAIN,
        "a call that starts now is in the main window"
    );
    let acts = pop_out(&mut p, true).unwrap();
    assert_eq!(owner(&acts), Some("call-2"));
}

#[test]
fn titles_say_the_name_or_nothing() {
    assert_eq!(window_title(Some("alice"), false), "alice — Sona");
    assert_eq!(window_title(Some("alice"), true), "Call — Sona");
    assert_eq!(window_title(None, false), "Call — Sona");
    assert_eq!(window_title(Some("  \u{7}\n "), false), "Call — Sona");
    assert_eq!(window_title(Some("a\nb\tc"), false), "a b c — Sona");
    let long = "x".repeat(200);
    assert_eq!(
        window_title(Some(&long), false).chars().count(),
        TITLE_MAX + " — Sona".chars().count()
    );
}

#[test]
fn picks_and_times_from_a_page_are_checked() {
    assert_eq!(
        clean_pick(Some("@bob:screen".into())).as_deref(),
        Some("@bob:screen")
    );
    assert_eq!(clean_pick(Some(String::new())), None);
    assert_eq!(clean_pick(Some("a\u{0}".into())), None);
    assert_eq!(clean_pick(Some("x".repeat(PICK_MAX + 1))), None);
    let now = 1_800_000_000_000u64;
    assert_eq!(
        clean_since(Some(now as f64 - 5_000.0), now),
        Some(now as f64 - 5_000.0)
    );
    assert_eq!(clean_since(Some(now as f64 + 3_600_000.0), now), None);
    assert_eq!(clean_since(Some(0.0), now), None);
    assert_eq!(clean_since(Some(f64::NAN), now), None);
}

/// Whose the frame channel is (the atomic every frame acknowledgement reads) is written in
/// the same step as the plan, under its lock: it never disagrees with the plan, so a hand-
/// over raced by "the call is over" cannot leave the main window without video. The only
/// test that drives the shared atomic.
#[test]
fn the_frames_owner_is_the_plans_after_every_step() {
    let mut p = Plan::default();
    let mut step = |i| super::step(&mut p, i);
    let pop = || Input::PopOut {
        in_call: true,
        title: "alice".into(),
        since_ms: None,
        pick: None,
        now_ms: 0,
    };
    step(pop()).unwrap();
    assert!(super::shows_call("call-1") && !super::shows_call(MAIN));
    step(Input::CallOver).unwrap();
    assert!(super::shows_call(MAIN) && !super::shows_call("call-1"));
    step(pop()).unwrap();
    assert!(super::shows_call("call-2") && !super::shows_call("call-1"));
    step(Input::Closed { gen: 2 }).unwrap();
    assert!(super::shows_call(MAIN));
    // A refused pop-out (no call) leaves it where it is.
    assert!(step(Input::PopOut {
        in_call: false,
        title: String::new(),
        since_ms: None,
        pick: None,
        now_ms: 0,
    })
    .is_err());
    assert!(super::shows_call(MAIN));
}

// ── Placement ──────────────────────────────────────────────────────────────────────────

const ONE: Screen = Screen {
    area: Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    },
    scale: 1.0,
};
const RIGHT_4K: Screen = Screen {
    area: Rect {
        x: 1920,
        y: 0,
        w: 3840,
        h: 2112,
    },
    scale: 2.0,
};

fn saved(x: i32, y: i32, w: u32, h: u32) -> Saved {
    Saved {
        rect: Rect { x, y, w, h },
        maximized: false,
    }
}

fn inside(r: Rect, s: &Screen) -> bool {
    r.x >= s.area.x
        && r.y >= s.area.y
        && i64::from(r.x) + i64::from(r.w) <= i64::from(s.area.x) + i64::from(s.area.w)
        && i64::from(r.y) + i64::from(r.h) <= i64::from(s.area.y) + i64::from(s.area.h)
}

#[test]
fn a_first_pop_out_is_centred_on_the_main_windows_screen() {
    let p = place(None, &[ONE, RIGHT_4K], Some(1), None).unwrap();
    assert_eq!(
        (p.rect.w, p.rect.h),
        (1920, 1200),
        "default size at that screen's scale"
    );
    assert!(inside(p.rect, &RIGHT_4K));
    assert_eq!(p.rect.x - RIGHT_4K.area.x, (3840 - 1920) / 2);
    assert!(!p.maximized);
    // No idea which screen: the first.
    let q = place(None, &[ONE, RIGHT_4K], None, None).unwrap();
    assert!(inside(q.rect, &ONE));
    // No screens at all: the window manager decides.
    assert_eq!(place(None, &[], Some(0), None), None);
}

#[test]
fn a_remembered_place_on_a_screen_that_exists_is_kept() {
    let s = saved(300, 200, 800, 450);
    assert_eq!(place(Some(s), &[ONE, RIGHT_4K], Some(0), None), Some(s));
    let m = Saved {
        maximized: true,
        ..saved(2400, 300, 1600, 900)
    };
    assert_eq!(place(Some(m), &[ONE, RIGHT_4K], Some(0), None), Some(m));
}

#[test]
fn a_place_on_a_screen_that_is_gone_moves_to_one_that_is_there() {
    // It was on the 4K screen to the right, which has been unplugged.
    let p = place(Some(saved(2400, 300, 1600, 900)), &[ONE], Some(0), None).unwrap();
    assert!(inside(p.rect, &ONE), "{p:?}");
}

#[test]
fn a_place_half_off_the_screen_is_pulled_back_on() {
    // Title bar still mostly on screen, the rest hanging off the bottom right.
    let p = place(Some(saved(1500, 900, 800, 450)), &[ONE], None, None).unwrap();
    assert!(inside(p.rect, &ONE), "{p:?}");
    assert_eq!((p.rect.w, p.rect.h), (800, 450), "the size is kept");
    // Title bar above the top of every screen: not grabbable, so it is placed afresh.
    let q = place(Some(saved(300, -600, 800, 450)), &[ONE], None, None).unwrap();
    assert!(inside(q.rect, &ONE), "{q:?}");
}

#[test]
fn a_remembered_size_too_big_for_the_screen_is_made_to_fit() {
    let p = place(Some(saved(10, 10, 5000, 3000)), &[ONE], None, None).unwrap();
    assert!(inside(p.rect, &ONE), "{p:?}");
    assert!(p.rect.w <= ONE.area.w && p.rect.h < ONE.area.h);
}

#[test]
fn never_smaller_than_the_minimum_when_the_screen_allows() {
    let p = place(Some(saved(10, 10, 300, 100)), &[ONE], None, None).unwrap();
    assert_eq!((p.rect.w, p.rect.h), (480, 270));
    // A tiny screen: as large as it allows, still on it.
    let tiny = Screen {
        area: Rect {
            x: 0,
            y: 0,
            w: 400,
            h: 240,
        },
        scale: 1.0,
    };
    let q = place(Some(saved(0, 0, 300, 100)), &[tiny], None, None).unwrap();
    assert!(inside(q.rect, &tiny), "{q:?}");
}

fn frame(x: i32, y: i32, w: u32, h: u32) -> Rect {
    Rect { x, y, w, h }
}

/// Neither window reaches into the other: the pop-out's frame is its content's size plus its
/// title band (40 logical at the screen's scale) from its top-left; `main` is a frame.
fn apart(pop: Rect, main: Rect, scale: f64) -> bool {
    let band = (40.0 * scale).round() as u32;
    let p = Rect {
        h: pop.h + band,
        ..pop
    };
    let (px0, px1) = (i64::from(p.x), i64::from(p.x) + i64::from(p.w));
    let (mx0, mx1) = (i64::from(main.x), i64::from(main.x) + i64::from(main.w));
    let (py0, py1) = (i64::from(p.y), i64::from(p.y) + i64::from(p.h));
    let (my0, my1) = (i64::from(main.y), i64::from(main.y) + i64::from(main.h));
    px1 <= mx0 || mx1 <= px0 || py1 <= my0 || my1 <= py0
}

#[test]
fn a_first_pop_out_opens_beside_the_main_window_when_its_screen_has_room() {
    // The main window on the left half of a full-HD screen: the pop-out on its right, at
    // the default size, level with its top, the whole of it on the screen.
    let main = frame(40, 60, 900, 700);
    let p = place(None, &[ONE, RIGHT_4K], Some(0), Some(main)).unwrap();
    assert_eq!((p.rect.w, p.rect.h), (960, 600), "{p:?}");
    assert_eq!(p.rect.x, 940 + 12, "right of it, a small gap between");
    assert_eq!(p.rect.y, 60, "level with its top");
    assert!(inside(p.rect, &ONE) && apart(p.rect, main, 1.0), "{p:?}");
    assert!(!p.maximized);
    // On the right half: on its left.
    let main = frame(1000, 0, 900, 700);
    let p = place(None, &[ONE], Some(0), Some(main)).unwrap();
    assert_eq!(p.rect.x + 960 + 12, 1000, "{p:?}");
    assert!(inside(p.rect, &ONE) && apart(p.rect, main, 1.0), "{p:?}");
}

#[test]
fn beside_it_smaller_when_the_room_is_short_of_the_default_size() {
    // A 1080-wide main window at the left of a 1600×900 screen: 508 px of room on its right.
    let small = Screen {
        area: frame(0, 0, 1600, 900),
        scale: 1.0,
    };
    let main = frame(0, 0, 1080, 757);
    let p = place(None, &[small], Some(0), Some(main)).unwrap();
    assert!(p.rect.w >= 480 && p.rect.w <= 508, "{p:?}");
    assert!(p.rect.h >= 270, "never under the minimum: {p:?}");
    let a = f64::from(p.rect.w) / f64::from(p.rect.h);
    assert!((a - 1.6).abs() < 0.02, "the default's shape: {p:?}");
    assert!(inside(p.rect, &small) && apart(p.rect, main, 1.0), "{p:?}");
    // At 200 %: the room and the size in physical pixels, the same outcome.
    let main2 = frame(1920, 0, 1600, 1600);
    let p = place(None, &[ONE, RIGHT_4K], Some(1), Some(main2)).unwrap();
    assert_eq!((p.rect.w, p.rect.h), (1920, 1200), "{p:?}");
    assert!(
        inside(p.rect, &RIGHT_4K) && apart(p.rect, main2, 2.0),
        "{p:?}"
    );
}

#[test]
fn over_the_main_window_as_before_when_there_is_no_room_beside_it() {
    // Maximised: centred on its screen, as a first pop-out always was.
    let max = frame(0, 0, 1920, 1040);
    let centred = place(None, &[ONE], Some(0), None).unwrap();
    assert_eq!(place(None, &[ONE], Some(0), Some(max)), Some(centred));
    // Centred and wide: 466 px either side, less than the narrowest pop-out.
    let wide = frame(466, 100, 988, 800);
    assert_eq!(place(None, &[ONE], Some(0), Some(wide)), Some(centred));
    // A main window mostly on another screen does not count for this one.
    let elsewhere = frame(1800, 0, 900, 700);
    assert_eq!(place(None, &[ONE], Some(0), Some(elsewhere)), Some(centred));
}

#[test]
fn a_remembered_place_wins_over_beside() {
    let s = saved(300, 200, 800, 450);
    let main = frame(40, 60, 900, 700);
    assert_eq!(place(Some(s), &[ONE], Some(0), Some(main)), Some(s));
}

#[test]
fn beside_a_main_window_low_on_the_screen_the_pop_out_stays_on_it() {
    // Its top near the screen's bottom: moved up so the pop-out (title bar included) fits.
    let main = frame(0, 700, 900, 340);
    let p = place(None, &[ONE], Some(0), Some(main)).unwrap();
    assert!(inside(p.rect, &ONE), "{p:?}");
    assert!(
        i64::from(p.rect.y) + i64::from(p.rect.h) + 40 <= 1040,
        "{p:?}"
    );
    assert!(apart(p.rect, main, 1.0), "{p:?}");
}
