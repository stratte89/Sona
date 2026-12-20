//! Screen sharing in group calls: the switch that gates all of it, the capability a device
//! advertises for it, and what each member device of a call advertised.
//!
//! **Capabilities travel inside the ratchet, in the offer.** Every member that joins a group
//! call sends each other member a `GroupCallOfferV2` for their pair leg — the leg's owner
//! (the smaller identity key) and the other side both, glare deciding only whose *ticket*
//! is used. So each side of every pair hears from the other at least once, end to end
//! encrypted and authenticated by the pair's own session, before a single media cell flows.
//! That is where `caps` rides. The alternative, an in-band hello on the media leg, would
//! put a message on every group leg that 1:1 voice legs never carry, and the relay could
//! then tell a group leg from a 1:1 one by its first cells; a leg with nothing shared must
//! stay indistinguishable from a voice call (docs/PROTOCOL.md, group calls).
//!
//! **One switch, read once per process ([`enabled`]); off, nothing changes on the wire.** An
//! explicit setting wins — the environment variable `SONA_GROUP_SHARE` (`1` on, `0` off),
//! and on Android, where an app gets no environment, the system property
//! `debug.sona.gshare` (`adb shell setprop debug.sona.gshare 1`, then restart the app) —
//! else [`DEFAULT_ON`], the release's choice. Off, this device advertises no caps, the
//! `caps` field is left out of the offer altogether, and the offer's bytes are exactly the
//! ones v0.1.68 sends. A v0.1.68 member ignores the field when it is there (payloads are
//! serde JSON without `deny_unknown_fields`) and sends none, which reads here as "voice
//! only".
//!
//! **Caps are per device, not per member.** Only the device that won its account's answer
//! joins legs (docs/PROTOCOL.md, group calls), and each of a member's devices may be a
//! different version. So what was learnt is keyed by the sending device's identity key —
//! the key its pair leg is known by — and "can this member see shares" is a question about
//! the device in the call (see [`PeerCaps`]).
//!
//! [`api`] is the seam the group media engine and the shell are built against.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

pub mod api;
pub mod run;

/// The capability: this device can send and receive screen shares in a group call (the
/// group media engine, its control messages, and its layers).
pub const GROUP_SHARE_CAP: &str = "gshare1";

/// Whether group screen sharing is on in a process nobody set it for — the release's
/// decision, and the one line that changes it. No test assumes what an unset switch means:
/// each takes the setting as a parameter or expects what its process's setting gives
/// (checked 2026-12-13: the desktop and client-core suites with this `true`, unset and
/// `=0`). A run that wants group sharing off whatever the default (a rig instance playing a
/// flag-off device) says `SONA_GROUP_SHARE=0`.
pub const DEFAULT_ON: bool = true;

/// The environment variable that sets group screen sharing: `1` on, `0` off. Read once.
pub const GROUP_SHARE_ENV: &str = "SONA_GROUP_SHARE";

/// Android's counterpart (an app is started with no environment of ours): the system
/// property `debug.sona.gshare`, `1` or `0` — `adb shell setprop`, no root, any phone. Read
/// once, like the variable: set it, then restart the app. (`debug.*` properties do not
/// survive a reboot.)
pub const GROUP_SHARE_PROP: &str = "debug.sona.gshare";

/// At most this many caps are kept per device, each at most [`MAX_CAP_LEN`] bytes. A
/// member's offer is authenticated but not trusted to be small: what is kept for it is
/// bounded whatever it sends. Far above anything a real client advertises.
const MAX_CAPS: usize = 16;
const MAX_CAP_LEN: usize = 32;

/// Whether group screen sharing is switched on for this process: an explicit setting if it
/// was given one ([`GROUP_SHARE_ENV`], else on Android [`GROUP_SHARE_PROP`]), else
/// [`DEFAULT_ON`]. Read once, on first use — and
/// everything it reads is there before the process runs a line of ours (the environment,
/// Android's system properties), so no caller can come too early.
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| resolve(explicit_setting(), DEFAULT_ON))
}

/// The setting this process was given, if any: the environment variable, else (Android) the
/// system property.
fn explicit_setting() -> Option<bool> {
    setting(std::env::var(GROUP_SHARE_ENV).ok().as_deref()).or_else(platform_setting)
}

/// What a value of the variable or the property says: `Some(true)` for exactly `1`,
/// `Some(false)` for exactly `0` (surrounding blanks aside), and nothing for anything else —
/// unset, empty, `yes`, `true`, `11` — which leaves the default. A switch that changes what
/// goes on the wire is not guessed at.
pub fn setting(value: Option<&str>) -> Option<bool> {
    match value.map(str::trim) {
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ => None,
    }
}

/// The switch: an explicit setting wins; without one, the default.
pub fn resolve(explicit: Option<bool>, default_on: bool) -> bool {
    explicit.unwrap_or(default_on)
}

/// Android: [`GROUP_SHARE_PROP`], read as `diag.rs` in the shell reads `debug.sona.diag`.
#[cfg(target_os = "android")]
fn platform_setting() -> Option<bool> {
    unsafe extern "C" {
        fn __system_property_get(name: *const u8, value: *mut u8) -> i32;
    }
    let name = std::ffi::CString::new(GROUP_SHARE_PROP).ok()?;
    // PROP_VALUE_MAX is 92; the call writes at most that, NUL included, and returns the
    // length (0 when the property is not set).
    let mut buf = [0u8; 92];
    let n = unsafe { __system_property_get(name.as_ptr().cast(), buf.as_mut_ptr()) };
    let len = usize::try_from(n).ok()?.min(buf.len());
    setting(std::str::from_utf8(&buf[..len]).ok())
}

#[cfg(not(target_os = "android"))]
fn platform_setting() -> Option<bool> {
    None
}

/// The caps a device with the feature `on` (or off) puts in its group-call offers.
pub fn caps_for(on: bool) -> Vec<String> {
    if on {
        vec![GROUP_SHARE_CAP.to_string()]
    } else {
        Vec::new()
    }
}

/// The caps this device advertises in every `GroupCallOfferV2` it sends.
pub fn local_group_caps() -> Vec<String> {
    caps_for(enabled())
}

/// Did these caps advertise group screen sharing?
pub fn supports_group_share(caps: &[String]) -> bool {
    caps.iter().any(|c| c == GROUP_SHARE_CAP)
}

/// What each member device of one group call advertised in its offers, keyed by the
/// device's ratchet identity key.
///
/// Learnt from every offer a device sends us for the call, **whichever side of glare it
/// lands on**: when we own the pair the peer's ticket is ignored, but its offer was still
/// its word on itself, and it is the only one we get — the owner never hears from the peer
/// again when it re-offers a dropped leg. So nothing here is tied to a leg: an entry lives
/// as long as the call does, through leg drops and re-offers, and a later offer from the
/// same device replaces it (a device that restarted may have come back as another version).
///
/// A device never heard from is unknown, and unknown is treated as voice only.
///
/// Cheap to clone and shared, like [`crate::groupcall::PeerGains`]: the shell keeps it on
/// the call, and the group media engine may read the same one live.
#[derive(Clone, Default, Debug)]
pub struct PeerCaps(Arc<Mutex<HashMap<String, Vec<String>>>>);

impl PeerCaps {
    /// Record what `peer_key` advertised in an offer it sent. Returns whether that changed
    /// what is known about it.
    pub fn learn(&self, peer_key: &str, caps: &[String]) -> bool {
        let caps: Vec<String> = caps
            .iter()
            .filter(|c| !c.is_empty() && c.len() <= MAX_CAP_LEN)
            .take(MAX_CAPS)
            .cloned()
            .collect();
        let mut known = self.0.lock().unwrap_or_else(|p| p.into_inner());
        known.insert(peer_key.to_string(), caps.clone()) != Some(caps)
    }

    /// What `peer_key` last advertised, or `None` if it has not sent us an offer.
    pub fn get(&self, peer_key: &str) -> Option<Vec<String>> {
        let known = self.0.lock().unwrap_or_else(|p| p.into_inner());
        known.get(peer_key).cloned()
    }

    /// Whether `peer_key` can take part in group screen sharing. Unknown is "no".
    pub fn group_share(&self, peer_key: &str) -> bool {
        self.get(peer_key)
            .is_some_and(|caps| supports_group_share(&caps))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exactly_one_or_zero_is_a_setting() {
        assert_eq!(setting(Some("1")), Some(true));
        assert_eq!(setting(Some(" 1\n")), Some(true));
        assert_eq!(setting(Some("0")), Some(false));
        assert_eq!(setting(Some("\t0 ")), Some(false));
        for none in [
            None,
            Some(""),
            Some(" "),
            Some("true"),
            Some("false"),
            Some("yes"),
            Some("no"),
            Some("on"),
            Some("off"),
            Some("11"),
            Some("00"),
            Some("-1"),
            Some("1 0"),
        ] {
            assert_eq!(setting(none), None, "{none:?}");
        }
    }

    /// The switch as a pure function of (what the process was told, the release default):
    /// an explicit `1` or `0` wins whatever the default; anything else is the default.
    #[test]
    fn an_explicit_setting_wins_and_nothing_else_overrides_the_default() {
        for default_on in [false, true] {
            for (value, on) in [
                (Some("1"), true),
                (Some("0"), false),
                (None, default_on),
                (Some(""), default_on),
                (Some("yes"), default_on),
                (Some("true"), default_on),
                (Some("2"), default_on),
            ] {
                assert_eq!(
                    resolve(setting(value), default_on),
                    on,
                    "{value:?} with the default {default_on}"
                );
            }
        }
    }

    #[test]
    fn the_caps_advertised_are_the_switch() {
        assert!(
            caps_for(false).is_empty(),
            "off: nothing to put on the wire"
        );
        assert_eq!(caps_for(true), vec![GROUP_SHARE_CAP.to_string()]);
        assert!(supports_group_share(&caps_for(true)));
        assert!(!supports_group_share(&caps_for(false)));
        assert!(!supports_group_share(&["media2".to_string()]));
    }

    #[test]
    fn caps_are_kept_per_device_and_replaced_by_its_next_offer() {
        let caps = PeerCaps::default();
        assert!(!caps.group_share("bob-phone"), "unknown is voice only");
        assert_eq!(caps.get("bob-phone"), None);
        assert!(caps.learn("bob-phone", &[]));
        assert_eq!(caps.get("bob-phone"), Some(Vec::new()), "known voice only");
        assert!(caps.learn("bob-desktop", &caps_for(true)));
        assert!(caps.group_share("bob-desktop"));
        assert!(
            !caps.group_share("bob-phone"),
            "a sibling's caps are its own"
        );
        // The same word again changes nothing; a restarted device may say otherwise.
        assert!(!caps.learn("bob-desktop", &caps_for(true)));
        assert!(caps.learn("bob-desktop", &[]));
        assert!(!caps.group_share("bob-desktop"));
        // Shared: a clone (the engine's) sees what the shell learns.
        let engine = caps.clone();
        caps.learn("carol", &caps_for(true));
        assert!(engine.group_share("carol"));
    }

    #[test]
    fn what_is_kept_for_a_device_is_bounded() {
        let caps = PeerCaps::default();
        let mut flood: Vec<String> = (0..100).map(|i| format!("cap{i}")).collect();
        flood.insert(0, "x".repeat(10_000));
        flood.insert(1, String::new());
        caps.learn("mallory", &flood);
        let kept = caps.get("mallory").unwrap();
        assert_eq!(kept.len(), MAX_CAPS);
        assert!(kept.iter().all(|c| !c.is_empty() && c.len() <= MAX_CAP_LEN));
    }
}
