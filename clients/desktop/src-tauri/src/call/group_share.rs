//! Screen sharing in group calls, on the shell's side: what the page is told about who in
//! the call can see a share, from the caps each member's device put in its offer; and
//! which call's switches a share command reaches.
//!
//! Everything here is behind the group-share switch (`client_core::groupshare::enabled`).
//! Off, the events are v0.1.68's to the byte, `call_status` has nothing new, and every
//! command answers in a group call what it answered before: the page sees exactly what it
//! saw. The page reads these shapes as they are (`src/js/89-groupstage.js`,
//! `90-groupcall.js`).

use std::collections::{BTreeMap, HashMap};

use client_core::groupshare::{supports_group_share, PeerCaps};

use crate::call::switches::CallMedia;
use crate::*;

/// What a share command in a group call answers, with the feature on, while this build
/// has no group media engine (`client_core::groupshare::run::ENGINE_BUILT`): group calls
/// then run `run_group_call`, voice only, and a capture nothing would send is not started.
pub(crate) const GROUP_SHARE_NOT_YET: &str = "Screen sharing in group calls is not available yet.";
/// What the camera button answers in a group call: cameras are not sent in group calls.
pub(crate) const GROUP_CAMERA: &str = "The camera is not available in group calls.";

/// The switches a share command acts on (`call_set_screen`, its audio, its apps): the 1:1
/// call's exactly as `live_media` finds them, or — group sharing on — the group call's.
/// Off, a group call is "no active call", as it always was.
pub(crate) fn share_switches(s: &Session) -> Result<&CallMedia, String> {
    share_switches_in(
        s,
        client_core::groupshare::enabled(),
        client_core::groupshare::run::ENGINE_BUILT,
    )
}

/// `engine`: this build carries the group media engine — with the feature on, a group
/// call runs it exactly when both are true (`group_media::engine_for`).
fn share_switches_in(s: &Session, on: bool, engine: bool) -> Result<&CallMedia, String> {
    if let Some((_, media)) = live_call(s) {
        return Ok(media);
    }
    match s.group_call.as_ref() {
        Some(g) if (on && engine) || g.stage.media() => Ok(&g.media),
        Some(_) if on => Err(GROUP_SHARE_NOT_YET.into()),
        _ => Err("no active call".into()),
    }
}

/// The camera button's switches: a 1:1 call's only. In a group call — feature on — it says
/// why rather than "no active call".
pub(crate) fn camera_switches(s: &Session) -> Result<&CallMedia, String> {
    camera_switches_in(s, client_core::groupshare::enabled())
}

fn camera_switches_in(s: &Session, on: bool) -> Result<&CallMedia, String> {
    match live_media(s) {
        Err(_) if s.group_call.as_ref().is_some_and(|g| on || g.stage.media()) => {
            Err(GROUP_CAMERA.into())
        }
        found => found,
    }
}

/// The switches a capture that stopped by itself turns off: the 1:1 call's, or a group
/// call's — feature on; off, nothing of a group call can be capturing.
pub(crate) fn capture_switches(s: &Session) -> Option<&CallMedia> {
    capture_switches_in(s, client_core::groupshare::enabled())
}

fn capture_switches_in(s: &Session, on: bool) -> Option<&CallMedia> {
    live_call(s).map(|(_, media)| media).or_else(|| {
        s.group_call
            .as_ref()
            .filter(|g| on || g.stage.media())
            .map(|g| &g.media)
    })
}

/// `peer_connected` for `username`. With the feature on and the member's device heard from,
/// it carries `gshare`: whether that device advertised `gshare1` (`false` = an older
/// version, which cannot see shares). Off, or never heard from, it is v0.1.68's event.
pub(crate) fn peer_connected_event(
    username: &str,
    gshare: Option<bool>,
    on: bool,
) -> serde_json::Value {
    let mut event = serde_json::json!({ "kind": "peer_connected", "username": username });
    if let (true, Some(gshare)) = (on, gshare) {
        event["gshare"] = gshare.into();
    }
    event
}

/// Tell the page a member's leg connected — and, with the feature `on`, whether the device
/// on that leg can see shares (it is the device that counts: caps are per device).
pub(crate) async fn emit_peer_connected(
    inner: &Arc<Mutex<Session>>,
    call_instance: &str,
    peer_key: &str,
    username: &str,
    on: bool,
) {
    let gshare = if on {
        let s = inner.lock().await;
        s.group_call
            .as_ref()
            .filter(|g| g.call_instance == call_instance)
            .and_then(|g| g.peer_caps.get(peer_key))
            .map(|caps| supports_group_share(&caps))
    } else {
        None
    };
    eng().emit("group_call", peer_connected_event(username, gshare, on));
}

/// For each member in the call, whether they can see a share (`{username: bool}`): the
/// same answer `peer_connected` gave, for a page reloaded mid-call. `connected` is the
/// call's device key → username map. A member is judged by the device in the call; one with
/// two devices connected at once — a rejoin from another device overlapping the old leg —
/// can if either can; one whose device never told us is left out (unknown).
pub(crate) fn member_caps(
    connected: &HashMap<String, String>,
    caps: &PeerCaps,
) -> serde_json::Value {
    let mut members: BTreeMap<&str, bool> = BTreeMap::new();
    for (device, username) in connected {
        if let Some(advertised) = caps.get(device) {
            *members.entry(username.as_str()).or_default() |= supports_group_share(&advertised);
        }
    }
    serde_json::json!(members)
}

/// [`member_caps`] of the live group call for `call_status` — `None` with the feature off,
/// so the status the page reads is v0.1.68's.
pub(crate) fn member_caps_status(g: &GroupCallCtl) -> Option<serde_json::Value> {
    feature_on(g).then(|| member_caps(&g.connected.lock().unwrap(), &g.peer_caps))
}

/// Group sharing is on for this call: the feature is, or — the same thing in a running
/// app — the call runs the group media engine (which only the feature starts).
fn feature_on(g: &GroupCallCtl) -> bool {
    client_core::groupshare::enabled() || g.stage.media()
}

/// The rest of what `call_status.group_active` gains with the feature on: everything a page
/// reloaded mid-call needs to put the stage back. `None` with the feature off.
pub(crate) fn stage_status(
    history: &client_core::History,
    g: &GroupCallCtl,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    stage_status_in(history, g, feature_on(g))
}

fn stage_status_in(
    history: &client_core::History,
    g: &GroupCallCtl,
    on: bool,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    use std::sync::atomic::Ordering::Relaxed;
    if !on {
        return None;
    }
    let connected = g.connected.lock().unwrap().clone();
    let name = |key: &str| {
        connected
            .get(key)
            .cloned()
            .or_else(|| super::auth::member_username(history, key))
            .unwrap_or_else(|| key.chars().take(8).collect())
    };
    let toggles = &g.media.toggles;
    let status = serde_json::json!({
        "video_ready": g.stage.media(),
        "screen_on": toggles.screen_on.load(Relaxed),
        "screen_audio_on": toggles.screen_audio_on.load(Relaxed),
        "screen_audio_available": crate::media_shell::screen_audio_available(),
        "streams": g.stage.streams_status(),
        "reach": g.stage.reach(name, super::group_pump::cant(&connected, &g.peer_caps)),
        "reconnecting": g.stage.reconnecting(),
    });
    match status {
        serde_json::Value::Object(status) => Some(status),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::system::switches_tests::a_group_call;
    use crate::call::system::tests::a_call;
    use client_core::groupshare::caps_for;

    /// Off, a share command in a group call answers what it answered before; on, it says
    /// why it cannot yet — and once the engine can, it reaches the group call's switches.
    /// A 1:1 call is found as it always was, either way.
    #[test]
    fn a_share_command_reaches_the_group_call_only_with_the_feature_on() {
        let s = Session {
            group_call: Some(a_group_call("ring", CallMedia::inert())),
            ..Default::default()
        };
        let group = |s: &Session| &s.group_call.as_ref().unwrap().media as *const CallMedia;
        for engine in [false, true] {
            assert_eq!(
                share_switches_in(&s, false, engine).err().as_deref(),
                Some("no active call"),
                "off: as v0.1.68"
            );
        }
        assert_eq!(
            share_switches_in(&s, true, false).err().as_deref(),
            Some(GROUP_SHARE_NOT_YET)
        );
        assert_eq!(
            share_switches_in(&s, true, true).map(|m| m as *const CallMedia),
            Ok(group(&s))
        );
        // The camera: never in a group call; off, the same "no active call" as before.
        assert_eq!(
            camera_switches_in(&s, false).err().as_deref(),
            Some("no active call")
        );
        assert_eq!(
            camera_switches_in(&s, true).err().as_deref(),
            Some(GROUP_CAMERA)
        );
        // A capture that stops by itself: nothing of a group call to turn off when off.
        assert!(capture_switches_in(&s, false).is_none());
        assert_eq!(
            capture_switches_in(&s, true).map(|m| m as *const CallMedia),
            Some(group(&s))
        );
        // No call at all: as before.
        let none = Session::default();
        assert_eq!(
            share_switches_in(&none, true, true).err().as_deref(),
            Some("no active call")
        );
        assert_eq!(
            camera_switches_in(&none, true).err().as_deref(),
            Some("no active call")
        );
        // A 1:1 call is the 1:1 call's switches, whatever the switch says.
        let one = Session {
            call: Some(a_call("ring", "room")),
            ..Default::default()
        };
        let call = |s: &Session| &s.call.as_ref().unwrap().media as *const CallMedia;
        for on in [false, true] {
            let found = share_switches_in(&one, on, true).map(|m| m as *const CallMedia);
            assert_eq!(found, Ok(call(&one)));
            let found = camera_switches_in(&one, on).map(|m| m as *const CallMedia);
            assert_eq!(found, Ok(call(&one)));
            let found = capture_switches_in(&one, on).map(|m| m as *const CallMedia);
            assert_eq!(found, Some(call(&one)));
        }
    }

    fn connected(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, u)| (k.to_string(), u.to_string()))
            .collect()
    }

    /// Off, the event is the one v0.1.68 sends, whatever is known.
    #[test]
    fn peer_connected_is_unchanged_with_the_feature_off() {
        for gshare in [None, Some(false), Some(true)] {
            assert_eq!(
                peer_connected_event("bob", gshare, false),
                serde_json::json!({ "kind": "peer_connected", "username": "bob" })
            );
        }
        assert_eq!(
            peer_connected_event("bob", Some(false), true),
            serde_json::json!({ "kind": "peer_connected", "username": "bob", "gshare": false })
        );
        assert_eq!(
            peer_connected_event("bob", None, true),
            serde_json::json!({ "kind": "peer_connected", "username": "bob" }),
            "unknown is left unsaid"
        );
    }

    #[test]
    fn a_member_is_judged_by_the_device_in_the_call() {
        let caps = PeerCaps::default();
        caps.learn("bob-phone", &[]); // v0.1.68 on the phone
        caps.learn("bob-desktop", &caps_for(true));
        caps.learn("carol", &caps_for(true));
        // "dave" never sent an offer we kept: unknown, left out.
        let on_phone = connected(&[("bob-phone", "bob"), ("carol", "carol"), ("dave", "dave")]);
        assert_eq!(
            member_caps(&on_phone, &caps),
            serde_json::json!({ "bob": false, "carol": true })
        );
        // Bob leaves on the phone and comes back on the desktop.
        let on_desktop = connected(&[("bob-desktop", "bob"), ("carol", "carol")]);
        assert_eq!(
            member_caps(&on_desktop, &caps),
            serde_json::json!({ "bob": true, "carol": true })
        );
        // Both of Bob's legs up for a moment: he can.
        let both = connected(&[("bob-phone", "bob"), ("bob-desktop", "bob")]);
        assert_eq!(
            member_caps(&both, &caps),
            serde_json::json!({ "bob": true })
        );
        assert_eq!(member_caps(&HashMap::new(), &caps), serde_json::json!({}));
    }
}
