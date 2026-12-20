//! System audio on Linux, one application that cannot be captured: named, tried again,
//! and — once ticked instead — greyed with its reason. `#[ignore]`d and opt-in, run like
//! [`super::live_system_test`] (`appaudio::live_left_out`), on a private rig only.

use std::sync::atomic::Ordering;
use std::time::Duration;

use super::live_system_test::{frames, live, share_starts, ticks, Reset};
use super::live_test::{tone_level, FarEnd, Player};
use super::pulse::{self, inject};
use super::*;
use crate::media_shell::SystemAudioSource;

/// One application whose capture is refused, under system audio: the share goes on app by
/// app with the others (the route is right; one application is not the route), names it
/// in the call settings, and takes it in once a retry succeeds. Then the same refusal for
/// a ticked application: tried afresh, and greyed in the list with its reason.
#[test]
#[ignore = "plays tones into the sound server; needs SONA_APPAUDIO_LIVE=1 and a private rig"]
fn one_application_that_cannot_be_captured_is_named_and_tried_again() {
    if !live() {
        return;
    }
    let _reset = Reset::new();
    let _other = Player::start("SonaTestOther", 440.0);
    let _refused = Player::start("SonaTestRefused", 660.0);
    let _far = FarEnd::play(0.0, 0.0);
    std::thread::sleep(Duration::from_millis(1000));
    let snap = pulse::Survey::open()
        .and_then(|mut s| s.snapshot())
        .expect("the server answers");
    let stream = snap
        .streams
        .iter()
        .find(|s| s.app == "SonaTestRefused")
        .expect("the player's stream");
    let (index, id) = (
        stream.index,
        format!("{}:{}", stream.pid.unwrap_or(0), stream.app),
    );
    inject::REFUSE_STREAM.store(index, Ordering::Relaxed);
    let _flag = share_starts();
    let mut src = SystemAudioSource::new();
    let (pcm, routes) = ticks(&mut src, Duration::from_secs(3));
    let tail = &pcm[pcm.len() / 2..];
    let (word, why) = status();
    eprintln!(
        "one refused: app by app {} of {} ticks; the other {:.0}, the refused one {:.2}; call settings: {word} ({why:?})",
        routes.iter().filter(|r| **r == Route::Mixed).count(),
        routes.len(),
        tone_level(tail, 440.0),
        tone_level(tail, 660.0)
    );
    assert!(
        routes.iter().all(|r| *r == Route::Mixed),
        "one application is not the route"
    );
    assert!(tone_level(tail, 440.0) > 7500.0 && tone_level(tail, 660.0) < 5.0);
    assert_eq!(word, "byapp");
    assert!(
        why.as_deref()
            .is_some_and(|w| w.contains("SonaTestRefused could not be captured")),
        "not named: {why:?}"
    );

    // The refusal passes: within the back-off it is captured, and no longer named.
    inject::REFUSE_STREAM.store(u32::MAX, Ordering::Relaxed);
    let (pcm, _) = ticks(&mut src, Duration::from_secs(12));
    let back = frames(&pcm).position(|f| tone_level(f, 660.0) > 6000.0);
    let (_, why) = status();
    eprintln!(
        "refusal over: the refused one in the share {:?} ms later; call settings reason {why:?}",
        back.map(|f| f * 20)
    );
    assert!(back.is_some(), "never tried again");
    assert_eq!(why, None);
    stopped();
    drop(src);
    std::thread::sleep(Duration::from_millis(1800));

    // Struck out under system audio, then ticked with system audio off: tried afresh and,
    // refused again, greyed with the reason rather than skipped in silence.
    inject::REFUSE_STREAM.store(index, Ordering::Relaxed);
    let _flag = share_starts();
    let mut src = SystemAudioSource::new();
    let _ = ticks(&mut src, Duration::from_secs(2));
    set_system(false);
    let listed = set_apps(vec![id.clone()]).expect("the list");
    assert!(listed.apps.iter().any(|a| a.id == id && a.selected));
    let _ = ticks(&mut src, Duration::from_secs(3));
    let row = list().apps.into_iter().find(|a| a.id == id);
    eprintln!("ticked after striking out under system audio: {row:?}");
    stopped();
    let row = row.expect("the application is still listed");
    assert!(
        !row.available && row.reason.as_deref().is_some_and(|r| r.contains("refused")),
        "a ticked application that cannot be captured is not greyed with its reason"
    );
}
