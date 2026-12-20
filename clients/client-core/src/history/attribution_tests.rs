//! The quarantine rule and what a resolve teaches it (`attribution`).

use std::time::Duration;

use super::*;
use crate::multidevice::{ResolvedDevices, RosterUpdate};

/// theo's history: maya's group with carol in it; maya a contact, carol not.
fn theos() -> History {
    let mut h = History::new();
    h.pin_contact("maya", "maya-key", true);
    h.groups.insert(
        "trio".into(),
        GroupRecord {
            members: [
                ("maya", "maya-key"),
                ("theo", "theo-key"),
                ("carol", "carol-key"),
            ]
            .into_iter()
            .map(|(username, key)| GroupMember {
                username: username.into(),
                identity_key: key.into(),
            })
            .collect(),
            ..GroupRecord::default()
        },
    );
    h
}

/// What `fetch_account_devices` returns for an account that publishes no roster.
fn single(key: &str) -> (ResolvedDevices, RosterUpdate) {
    (
        ResolvedDevices {
            primary_key: key.into(),
            roster_seq: None,
            devices: vec![RosterDevice {
                device_id: crate::PRIMARY_DEVICE_ID.into(),
                identity_key: key.into(),
                signing_key: String::new(),
            }],
        },
        RosterUpdate::Absent {
            primary_key: key.into(),
            binding_seq: 1,
        },
    )
}

/// After a resolve finds carol's key to be her one KT-bound device, her events are
/// attributed — for that key and that name only, and not for ever — and she is not made a
/// contact by it.
#[test]
fn a_resolved_single_device_binding_is_attributed_for_its_name_only() {
    let mut h = theos();
    assert_eq!(
        h.device_resolution_candidate("carol-key", "carol"),
        Some("carol".into())
    );
    let (resolved, update) = single("carol-key");
    h.apply_resolved("carol", &resolved, &update).unwrap();
    assert_eq!(h.device_resolution_candidate("carol-key", "carol"), None);
    // Another key claiming carol, or carol's key claiming another member: still held.
    assert_eq!(
        h.device_resolution_candidate("mallory-key", "carol"),
        Some("carol".into())
    );
    assert_eq!(
        h.device_resolution_candidate("carol-key", "maya"),
        Some("maya".into())
    );
    // Nothing pinned, nothing made a contact.
    assert!(h.pinned_roster("carol").is_none());
    assert_eq!(h.pinned_contact_key("carol"), None);
    assert_eq!(h.username_for_peer("carol-key"), None);
    // And not for ever: past the TTL the next event is re-resolved.
    h.age_kt_bindings(KT_BINDING_TTL + Duration::from_secs(1));
    assert_eq!(
        h.device_resolution_candidate("carol-key", "carol"),
        Some("carol".into())
    );
}

/// The binding is never written to disk: a reopened history re-resolves.
#[test]
fn a_remembered_binding_is_not_persisted() {
    let mut h = theos();
    let (resolved, update) = single("carol-key");
    h.apply_resolved("carol", &resolved, &update).unwrap();
    let key = [9u8; 32];
    let reopened = History::open(&key, &h.seal(&key));
    assert_eq!(
        reopened.device_resolution_candidate("carol-key", "carol"),
        Some("carol".into())
    );
}

/// A roster that vanished after we pinned it is still a rollback, and nothing is
/// remembered from it.
#[test]
fn a_rollback_remembers_nothing() {
    let mut h = theos();
    let devices = vec![RosterDevice {
        device_id: crate::PRIMARY_DEVICE_ID.into(),
        identity_key: "carol-key".into(),
        signing_key: String::new(),
    }];
    h.pin_roster("carol", 1, 0, "carol-key", devices).unwrap();
    let (resolved, update) = single("carol-key");
    assert!(h.apply_resolved("carol", &resolved, &update).is_err());
    assert!(!h.kt_bound("carol-key", "carol"));
}

/// A member who left (or was removed from) every group they share with us, and is no
/// contact, is no account we know: not quarantined at all — the stranger path — and a
/// remembered binding gives them nothing more.
#[test]
fn a_former_member_is_a_stranger_with_or_without_a_binding() {
    let mut h = theos();
    let (resolved, update) = single("carol-key");
    h.apply_resolved("carol", &resolved, &update).unwrap();
    h.groups
        .get_mut("trio")
        .unwrap()
        .members
        .retain(|m| m.username != "carol");
    assert_eq!(h.device_resolution_candidate("carol-key", "carol"), None);
    assert_eq!(h.device_resolution_candidate("mallory-key", "carol"), None);
    assert_eq!(h.group_member_username("carol-key"), None);
}

/// A group member is named by the group that lists them, when no contact names them; a key
/// two groups list under different names is not named.
#[test]
fn a_group_member_is_named_by_the_group() {
    let mut h = theos();
    assert_eq!(h.group_member_username("carol-key"), Some("carol".into()));
    assert_eq!(h.group_member_username("mallory-key"), None);
    h.groups.insert(
        "other".into(),
        GroupRecord {
            members: vec![GroupMember {
                username: "caroline".into(),
                identity_key: "carol-key".into(),
            }],
            ..GroupRecord::default()
        },
    );
    assert_eq!(h.group_member_username("carol-key"), None);
    h.groups.get_mut("other").unwrap().left = true;
    assert_eq!(h.group_member_username("carol-key"), Some("carol".into()));
}
