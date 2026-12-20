//! The stage on its own: what the page is told about members' streams, and what it says
//! back — no engine, no session.

use super::*;
use serde_json::json;

const CAROL: &str = "carol-key";
const DAVE: &str = "dave-key";

fn on_event(id: u8, user: &str, since: u64, served: Option<&str>) -> Value {
    let mut event = json!({
        "kind": "member_stream", "username": user, "stream": "screen", "id": id,
        "on": true, "since": since,
    });
    if let Some(served) = served {
        event["served"] = served.into();
    }
    event
}

fn off_event(id: u8, user: &str, why: &str) -> Value {
    json!({
        "kind": "member_stream", "username": user, "stream": "screen", "id": id,
        "on": false, "reason": why,
    })
}

/// A share comes on, is served as a thumbnail and then reduced, stops; a camera (out of
/// scope this round) never reaches the page.
#[test]
fn a_share_is_told_on_served_and_off() {
    let stage = GroupStage::new(true);
    assert_eq!(
        stage.track_on(CAROL, "carol", Track::Screen, 1000),
        Some(on_event(3, "carol", 1000, None))
    );
    assert_eq!(stage.track_on(CAROL, "carol", Track::Camera, 1000), None);
    assert_eq!(
        stage.serving(CAROL, Track::Camera, Layer::Full, false),
        None
    );
    assert_eq!(
        stage.serving(CAROL, Track::Screen, Layer::Thumb, false),
        Some(on_event(3, "carol", 1000, Some("thumb")))
    );
    assert_eq!(
        stage.serving(CAROL, Track::Screen, Layer::Thumb, false),
        None,
        "the same again changes nothing"
    );
    assert_eq!(
        stage.serving(CAROL, Track::Screen, Layer::Thumb, true),
        Some(on_event(3, "carol", 1000, Some("reduced")))
    );
    assert_eq!(
        stage.serving(CAROL, Track::Screen, Layer::Full, false),
        Some(on_event(3, "carol", 1000, Some("full")))
    );
    // `Layer::None`: no label at all.
    assert_eq!(
        stage.serving(CAROL, Track::Screen, Layer::None, false),
        Some(on_event(3, "carol", 1000, None))
    );
    assert_eq!(
        stage.streams_status(),
        json!([{ "username": "carol", "stream": "screen", "id": 3, "since": 1000 }])
    );
    let end = stage
        .track_off(CAROL, Track::Screen, Ended::Stopped)
        .unwrap();
    assert_eq!(end.id, 3);
    assert_eq!(end.event, off_event(3, "carol", "stopped"));
    assert_eq!(stage.track_off(CAROL, Track::Screen, Ended::Stopped), None);
    assert_eq!(stage.streams_status(), json!([]));
    // Stopped is over: back on, it is a new share (since, served).
    assert_eq!(
        stage.track_on(CAROL, "carol", Track::Screen, 5000),
        Some(on_event(3, "carol", 5000, None)),
        "the same id: a dropped leg or a stop never lets it go"
    );
}

/// What the sharer said it serves before its announcement is handled: the announcement
/// carries it, with when the stream began (not "never").
#[test]
fn serving_said_first_comes_with_the_announcement() {
    let stage = GroupStage::new(true);
    assert_eq!(
        stage.serving(CAROL, Track::Screen, Layer::Thumb, false),
        None
    );
    assert_eq!(
        stage.track_on(CAROL, "carol", Track::Screen, 700),
        Some(on_event(3, "carol", 700, Some("thumb")))
    );
}

/// A dropped leg ends its streams ("dropped") but keeps when they began, what was served
/// and what the page said of them: back, the share is the same share in the same place.
/// A leave forgets all of it and gives the id back.
#[test]
fn a_drop_keeps_the_stream_and_a_leave_does_not() {
    let stage = GroupStage::new(true);
    stage.track_on(CAROL, "carol", Track::Screen, 1000);
    stage.serving(CAROL, Track::Screen, Layer::Full, false);
    assert!(stage.page_says(3, Some(false)));
    let ended = stage.member_off(CAROL, Ended::Dropped);
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].event, off_event(3, "carol", "dropped"));
    assert_eq!(stage.focus().get(CAROL), Layer::Full, "the pick is kept");
    assert_eq!(
        stage.audible(CAROL, Some("carol")),
        Some(50),
        "still on stage"
    );
    assert_eq!(
        stage.track_on(CAROL, "carol", Track::Screen, 9000),
        Some(on_event(3, "carol", 1000, Some("full"))),
        "the same stream, in the same place in the order"
    );
    // The leave: the id goes back, the page's word with it.
    stage.page_says(3, Some(true));
    let ended = stage.release_member(CAROL);
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].event, off_event(3, "carol", "left"));
    assert_eq!(stage.get(CAROL, Track::Screen), None);
    assert_eq!(
        stage.focus().get(CAROL),
        Layer::Full,
        "forgotten: a page that says nothing gets the full stream"
    );
    // A frame still in flight from the leaver takes nothing back...
    assert_eq!(stage.frame_id(CAROL, Track::Screen), None);
    // ...nor does a page word about the id she had.
    assert!(!stage.page_says(3, Some(false)));
    // Back in the call (her announcement): a member again, her old id again.
    assert_eq!(
        stage.track_on(CAROL, "carol", Track::Screen, 20_000),
        Some(on_event(3, "carol", 20_000, None))
    );
    assert_eq!(stage.frame_id(CAROL, Track::Screen), Some(3));
}

/// A frame of a share not announced yet binds its id (the page holds it until the
/// announcement); anything but a share binds nothing.
#[test]
fn a_frame_before_the_announcement_binds_the_same_id() {
    let stage = GroupStage::new(true);
    assert_eq!(stage.frame_id(DAVE, Track::Screen), Some(3));
    assert_eq!(stage.frame_id(DAVE, Track::Camera), None);
    assert_eq!(stage.get(DAVE, Track::Camera), None);
    assert_eq!(
        stage.track_on(DAVE, "dave", Track::Screen, 1),
        Some(on_event(3, "dave", 1, None))
    );
}

/// Only the share on the stage is heard, at its sharer's own level; with no stage said, one
/// sharer's at a time.
#[test]
fn only_the_stage_s_share_is_heard_at_its_sharer_s_level() {
    let stage = GroupStage::new(true);
    stage.track_on(CAROL, "carol", Track::Screen, 1);
    stage.track_on(DAVE, "dave", Track::Screen, 2);
    // Nothing said yet: whoever's sound came first, until it pauses.
    assert_eq!(stage.audible(CAROL, Some("carol")), Some(50));
    assert_eq!(stage.audible(DAVE, Some("dave")), None);
    // Dave on the stage, Carol a thumbnail.
    assert!(stage.page_says(4, Some(false)));
    assert!(stage.page_says(3, Some(true)));
    assert_eq!(stage.focus().get(DAVE), Layer::Full);
    assert_eq!(stage.focus().get(CAROL), Layer::Thumb);
    assert_eq!(stage.audible(CAROL, Some("carol")), None);
    assert_eq!(stage.audible(DAVE, Some("dave")), Some(50));
    stage.set_share_gain("dave", 140);
    assert_eq!(stage.audible(DAVE, Some("dave")), Some(140));
    stage.set_share_muted("dave", true);
    assert_eq!(stage.audible(DAVE, Some("dave")), Some(0));
    assert_eq!(stage.share_volume("dave"), (140, true), "the slider kept");
    stage.set_share_muted("dave", false);
    assert_eq!(stage.share_volume("dave"), (140, false));
    assert_eq!(stage.share_volume("carol"), (50, false), "per sharer");
    // Dave leaves the stage for a thumbnail: nobody is on it, and no one is heard until
    // the page puts someone there (nor is a thumbnail's sound).
    assert!(stage.page_says(4, Some(true)));
    assert_eq!(stage.audible(DAVE, Some("dave")), None);
    // Absent `thumb` is the full stream (a page that says nothing gets it).
    assert!(stage.page_says(3, None));
    assert_eq!(stage.audible(CAROL, Some("carol")), Some(50));
    // An id nobody holds, or a 1:1 one, is not a member's stream.
    assert!(!stage.page_says(9, Some(false)));
    assert!(!stage.page_says(2, Some(false)));
}

/// Who receives our share, by name; several devices of one member are one name.
#[test]
fn reach_is_by_name() {
    let stage = GroupStage::new(true);
    stage.set_viewers(
        vec![CAROL.into(), "carol-phone".into()],
        vec![DAVE.into()],
        vec![DAVE.into()],
    );
    let name = |key: &str| key.split('-').next().unwrap().to_string();
    assert_eq!(
        stage.reach(name, vec!["erin".into()]),
        json!({ "seen": ["carol", "dave"], "cant": ["erin"], "limited": ["dave"] })
    );
    stage.set_viewers(Vec::new(), Vec::new(), Vec::new());
    assert_eq!(
        stage.reach(name, Vec::new()),
        json!({ "seen": [], "cant": [], "limited": [] })
    );
}

/// A member whose leg dropped is reconnecting until they are heard (on any device), leave,
/// or the window runs out.
#[test]
fn reconnecting_lasts_until_back_gone_or_the_window() {
    let stage = GroupStage::new(false);
    let now = TokioInstant::now();
    let soon = now + Duration::from_secs(5);
    assert_eq!(stage.next_lapse(), None);
    stage.heard(CAROL, "carol");
    assert!(stage.was_heard(CAROL) && !stage.was_heard(DAVE));
    stage.dropped(CAROL, "carol", soon);
    stage.dropped(DAVE, "dave", soon + Duration::from_secs(1));
    assert_eq!(stage.reconnecting(), vec!["carol", "dave"]);
    assert_eq!(stage.next_lapse(), Some(soon));
    // Carol back on another device: no longer reconnecting.
    stage.heard("carol-desktop", "carol");
    assert_eq!(stage.reconnecting(), vec!["dave"]);
    // Not yet; then Dave's window runs out — unless he is in the call on another device.
    assert!(stage.lapsed(now, &HashSet::new()).is_empty());
    let later = soon + Duration::from_secs(2);
    let dave_elsewhere = HashSet::from(["dave".to_string()]);
    assert!(stage.lapsed(later, &dave_elsewhere).is_empty());
    assert!(
        stage.reconnecting().is_empty(),
        "his window is over either way"
    );
    stage.dropped(DAVE, "dave", soon);
    assert_eq!(stage.lapsed(later, &HashSet::new()), vec!["dave"]);
    // A leave ends it at once.
    stage.dropped(CAROL, "carol", soon);
    stage.release_member(CAROL);
    assert_eq!(stage.next_lapse(), None);
}

/// The live stage is the newest call's, and a call that ends lets go of its own only.
#[test]
fn the_live_stage_is_let_go_by_its_own_call_only() {
    let _rigs = super::super::group_media_tests::RIGS.blocking_lock();
    let first = GroupStage::new(true);
    let held = CallStage::live(first.clone());
    assert!(live().is_some_and(|s| s.same(&first)));
    let second = GroupStage::new(true);
    let newer = CallStage::live(second.clone());
    drop(held);
    assert!(
        live().is_some_and(|s| s.same(&second)),
        "the older call let go of the newer one's"
    );
    drop(newer);
    assert!(live().is_none());
    // A voice call's stage is never live.
    let voice = CallStage::voice(GroupStage::new(false));
    assert!(live().is_none() && !voice.media());
}
