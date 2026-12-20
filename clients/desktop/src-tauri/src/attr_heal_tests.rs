//! The attribution quarantine and its replay (`attr_heal`), through the real handlers, the
//! key-transparency resolve played by what it returns. Carol is a member of Alice's group
//! and not Bob's contact; she never linked a device, so the relay holds no roster for her
//! and KT binds her name to her one key.

use crate::attr_heal::{quarantine, replay_resolved};
use crate::call::group_test_mesh::Group;
use crate::call::group_test_mesh::*;
use crate::*;
use client_core::history::RosterDevice;
use client_core::multidevice::{ResolvedDevices, RosterUpdate};

struct Two {
    g: Group,
    bob: Device,
    carol: Device,
    carol_name: String,
}

/// Bob and Carol in Alice's group, not each other's contacts, sessions both ways.
fn two() -> Two {
    let alice = account("alice");
    let (mut bob, carol) = (account("bob"), account("carol"));
    let mut carol = carol;
    let bundle = carol.ratchet().create_bundle();
    bob.ratchet().establish_outbound(&bundle).unwrap();
    let keys = [&bob, &carol].map(|a| a.ratchet_ref().identity_key());
    let g = group_with(
        &alice,
        &[("bob", &keys[0]), ("carol", &keys[1])],
        client_core::callstate::CALL_RING_TIMEOUT_SECS,
    );
    let bob = device_knowing(&g, bob, &keys[0], |name| name == "alice");
    let carol = device_knowing(&g, carol, &keys[1], |name| name == "alice");
    Two {
        g,
        bob,
        carol,
        carol_name: "carol".into(),
    }
}

/// What `fetch_account_devices` returns for an account with no roster.
fn single(key: &str) -> (ResolvedDevices, RosterUpdate) {
    (
        ResolvedDevices {
            primary_key: key.into(),
            roster_seq: None,
            devices: vec![RosterDevice {
                device_id: client_core::PRIMARY_DEVICE_ID.into(),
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

impl Two {
    /// A 1:1 message from Carol to Bob, sealed for real (Bob opens Carol's way back first).
    async fn carols_message(&self, body: &str) -> InboundEvent {
        // Bob's first message opens the session both ways.
        let hello = {
            let mut s = self.bob.inner.lock().await;
            let account = s.account.as_mut().unwrap();
            self.bob
                .client
                .prepare_message(
                    account,
                    &contact_for(&self.carol_name, &self.carol.key),
                    "hi",
                )
                .unwrap()
                .envelope
        };
        assert!(self.carol.open(&hello).await.is_some());
        let envelope = {
            let mut s = self.carol.inner.lock().await;
            let account = s.account.as_mut().unwrap();
            self.carol
                .client
                .prepare_message(account, &contact_for("bob", &self.bob.key), body)
                .unwrap()
                .envelope
        };
        self.bob.open(&envelope).await.expect("for bob")
    }

    /// Bob's delivery loop with `event`: quarantined, then — the resolve of `username`
    /// having found `resolved` — replayed. Returns whether it was quarantined.
    async fn deliver_resolved(
        &self,
        event: InboundEvent,
        username: &str,
        (resolved, update): (ResolvedDevices, RosterUpdate),
    ) -> bool {
        let mut s = self.bob.inner.lock().await;
        let Some(resolve) = quarantine(&mut s, &event) else {
            s.history.apply(&event);
            return false;
        };
        assert_eq!(resolve.as_deref(), Some(username));
        s.attr_inflight.remove(username);
        let events = s.pending_attr.remove(username).unwrap_or_default();
        s.history
            .apply_resolved(username, &resolved, &update)
            .unwrap();
        let _ = replay_resolved(&mut s, username, events, &resolved);
        true
    }
}

/// **(b)** Carol's first 1:1 message to Bob: quarantined (her key is unseen, her name a
/// member's), and after the resolve finds it to be her KT binding it opens a message
/// request — as a stranger's does. It used to be dropped as a spoof. Her next message is
/// not quarantined again, and she is not made a contact.
#[tokio::test]
async fn a_members_first_message_opens_a_request_after_the_resolve() {
    let t = two();
    let first = t.carols_message("hello bob").await;
    let held = t
        .deliver_resolved(first, "carol", single(&t.carol.key))
        .await;
    assert!(held, "the premise: quarantined");
    let s = t.bob.inner.lock().await;
    assert!(
        s.history.request_pending_for_key(&t.carol.key),
        "carol's message was dropped as a spoof"
    );
    assert_eq!(s.history.pinned_contact_key("carol"), None);
    drop(s);
    let second = t.carols_message("again").await;
    let held = t
        .deliver_resolved(second, "carol", single(&t.carol.key))
        .await;
    assert!(!held, "quarantined and re-resolved again");
}

/// A call signal of hers, after a resolve found her binding, is not quarantined and
/// re-resolved again (a call is a handful of signals; each used to wait on its own KT
/// round trip) — she has no request or contact row that would spare it otherwise.
#[tokio::test]
async fn a_members_call_signals_are_not_held_again_after_a_resolve() {
    let t = two();
    let ring = || offer(&t.g.group_id, &t.g.ring, "carol", &t.carol.key, &ticket());
    let mut s = t.bob.inner.lock().await;
    assert_eq!(quarantine(&mut s, &ring()), Some(Some("carol".into())));
    s.attr_inflight.remove("carol");
    let events = s.pending_attr.remove("carol").unwrap_or_default();
    let (resolved, update) = single(&t.carol.key);
    s.history
        .apply_resolved("carol", &resolved, &update)
        .unwrap();
    let _ = replay_resolved(&mut s, "carol", events, &resolved);
    assert_eq!(quarantine(&mut s, &ring()), None, "held again");
    assert!(s.pending_attr.is_empty());
}

/// **(c)** A key that is not Carol's binding, claiming her name: still dropped after the
/// resolve — no request, nothing recorded.
#[tokio::test]
async fn a_key_claiming_a_members_name_is_still_dropped() {
    let t = two();
    let mallory = account("mallory").ratchet_ref().identity_key();
    let spoof = InboundEvent::Message {
        sender_identity_key: mallory.clone(),
        sender_username: "carol".into(),
        msg_id: client_core::callstate::random_call_id(),
        body: "it is me, carol".into(),
        sent_at: now_secs(),
        reply: None,
        expire_secs: None,
        forwarded: false,
    };
    assert!(
        t.deliver_resolved(spoof, "carol", single(&t.carol.key))
            .await
    );
    let s = t.bob.inner.lock().await;
    assert!(!s.history.request_pending_for_key(&mallory));
    assert!(s
        .history
        .contacts()
        .iter()
        .all(|(_, pin)| pin.identity_key != mallory));
}

/// **(d)** Unchanged: a contact's device her verified roster lists is attributed to her
/// once the resolve pins it (her conversation, no request), and a key outside the roster is
/// dropped.
#[tokio::test]
async fn a_contacts_linked_device_is_attributed_by_its_roster() {
    let t = two();
    let laptop = account("carol").ratchet_ref().identity_key();
    let mallory = account("mallory").ratchet_ref().identity_key();
    t.bob
        .inner
        .lock()
        .await
        .history
        .pin_contact("carol", &t.carol.key, true);
    let devices = [
        ("0", t.carol.key.clone()),
        (&*"ab".repeat(16), laptop.clone()),
    ]
    .map(|(device_id, identity_key)| RosterDevice {
        device_id: device_id.into(),
        identity_key,
        signing_key: String::new(),
    })
    .to_vec();
    let roster = || {
        (
            ResolvedDevices {
                primary_key: t.carol.key.clone(),
                roster_seq: Some(0),
                devices: devices.clone(),
            },
            RosterUpdate::Verified {
                binding_seq: 1,
                seq: 0,
                primary_key: t.carol.key.clone(),
                devices: devices.clone(),
            },
        )
    };
    let from = |key: &str, body: &str| InboundEvent::Message {
        sender_identity_key: key.into(),
        sender_username: "carol".into(),
        msg_id: client_core::callstate::random_call_id(),
        body: body.into(),
        sent_at: now_secs(),
        reply: None,
        expire_secs: None,
        forwarded: false,
    };
    assert!(
        t.deliver_resolved(from(&laptop, "from my laptop"), "carol", roster())
            .await
    );
    assert!(
        t.deliver_resolved(from(&mallory, "me too"), "carol", roster())
            .await
    );
    let s = t.bob.inner.lock().await;
    assert_eq!(s.history.attribute_device(&laptop), t.carol.key);
    let thread = s.history.messages(&t.carol.key);
    assert!(thread.iter().any(|m| m.body == "from my laptop"));
    assert!(!thread.iter().any(|m| m.body == "me too"));
    assert!(!s.history.request_pending_for_key(&t.carol.key));
}
