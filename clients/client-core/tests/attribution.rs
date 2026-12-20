//! Attribution of a sender no roster maps and no contact pins, who claims the name of a
//! group member or contact (`History::device_resolution_candidate`): the shell quarantines
//! the event and re-resolves the claimed account from key transparency
//! (`Client::resolve_account_devices`), then lets through what the resolve verified.
//!
//! Through the real relay and its KT log. An account that never linked a device publishes
//! no roster — `/v1/kt/roster/<hash>` is a 404 — so its KT binding is its only device.

use client_core::{Client, GroupMemberEntry, GroupMembershipEpoch, History, InboundEvent};
use crypto_core::create_account_with_username;

mod common;
use common::spawn_relay;

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// theo and carol share maya's group "trio" and are not each other's contacts; neither
/// ever linked a device. carol's events at theo come from a key theo has never seen — the
/// key the transparency log binds to "carol". They used to be dropped as a spoof even
/// after the re-resolve: no roster, so nothing was pinned, and the same rule fired again.
/// Now the resolve that verified it attributes it (and remembers it for a while, so the
/// next event is not quarantined and re-resolved again). A key that is NOT carol's binding,
/// claiming her name, is still dropped. And carol is not made a contact: her first 1:1
/// message opens a request, as any stranger's does.
#[tokio::test]
async fn a_member_on_one_device_is_attributed_by_key_transparency() {
    let (base, ws, _state) = spawn_relay().await;
    let pinned = Client::fetch_kt_pubkey(&base, None).await.unwrap();
    let client = Client::new(&base, &ws, &pinned);
    let (mut maya, _) = create_account_with_username("maya", "Maya-Password-123!").unwrap();
    let (mut theo, _) = create_account_with_username("theo", "Theo-Password-123!").unwrap();
    let (mut carol, _) = create_account_with_username("carol", "Carol-Password-123!").unwrap();
    let (mut mallory, _) =
        create_account_with_username("mallory", "Mallory-Password-123!").unwrap();
    for account in [&mut maya, &mut theo, &mut carol, &mut mallory] {
        client.register(account, 5).await.unwrap();
    }
    let key = |a: &crypto_core::Account| a.ratchet_ref().identity_key();
    let (carol_key, mallory_key) = (key(&carol), key(&mallory));

    // theo's view: maya's group with carol in it, and maya as a contact.
    let mut h = History::new();
    h.pin_contact("maya", &key(&maya), true);
    let members = [
        ("maya", key(&maya)),
        ("theo", key(&theo)),
        ("carol", carol_key.clone()),
    ]
    .into_iter()
    .map(|(username, identity_key)| GroupMemberEntry {
        username: username.into(),
        identity_key,
    })
    .collect();
    let epoch = GroupMembershipEpoch::genesis(
        "trio".into(),
        members,
        maya.ratchet_ref().signing_key(),
        key(&maya),
        now(),
        |p| maya.ratchet_ref().sign(p),
    );
    h.adopt_group_epoch(&epoch);

    // Quarantined: an unseen key claiming a member's name.
    assert_eq!(
        h.device_resolution_candidate(&carol_key, "carol"),
        Some("carol".to_string())
    );
    let resolved = client
        .resolve_account_devices(&mut h, "carol")
        .await
        .unwrap();
    assert_eq!(resolved.roster_seq, None, "carol publishes no roster");
    assert_eq!(resolved.primary_key, carol_key);
    assert!(resolved.devices.iter().all(|d| d.identity_key == carol_key));

    // Attributed by the resolve — and still so for her next event, without another.
    assert_eq!(
        h.device_resolution_candidate(&carol_key, "carol"),
        None,
        "carol's own KT-bound key, dropped as a spoof after the resolve"
    );
    // Anyone else claiming her name is still a spoof.
    assert_eq!(
        h.device_resolution_candidate(&mallory_key, "carol"),
        Some("carol".to_string())
    );
    // Not a contact for it.
    assert_eq!(h.username_for_peer(&carol_key), None);
    assert_eq!(h.pinned_contact_key("carol"), None);

    // Her first 1:1 message opens a request, as any stranger's does.
    let theo_contact = client.add_contact(&mut carol, "theo").await.unwrap();
    let hello = client
        .prepare_message(&mut carol, &theo_contact, "hi theo")
        .unwrap();
    client.post_envelope(&hello.envelope).await.unwrap();
    let inbox = client.fetch_inbox(&mut theo).await.unwrap();
    let message = inbox
        .iter()
        .find(|e| matches!(e, InboundEvent::Message { body, .. } if body == "hi theo"))
        .expect("carol's message");
    assert_eq!(
        message.attribution_claim(),
        Some((carol_key.as_str(), "carol"))
    );
    assert_eq!(h.device_resolution_candidate(&carol_key, "carol"), None);
    h.apply(message);
    assert!(
        h.request_pending_for_key(&carol_key),
        "a stranger's first message opens a request"
    );
    assert_eq!(h.pinned_contact_key("carol"), None);
}

/// Unchanged: a contact's newly linked device is attributed once the resolve pins her
/// verified roster, and a key outside that roster is not.
#[tokio::test]
async fn a_contacts_linked_device_is_attributed_by_its_roster_as_before() {
    let (base, ws, _state) = spawn_relay().await;
    let pinned = Client::fetch_kt_pubkey(&base, None).await.unwrap();
    let client = Client::new(&base, &ws, &pinned);
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut mallory, _) =
        create_account_with_username("mallory", "Mallory-Password-123!").unwrap();
    client.register(&mut alice, 5).await.unwrap();
    client.register(&mut mallory, 5).await.unwrap();
    let mut alice_hist = History::new();
    let (mut alice2, _) = create_account_with_username("alice", "Device2-Password-99!").unwrap();
    let req = client.create_link_request(&alice2);
    client
        .authorize_link(&alice, &mut alice_hist, &req, "Alice-Password-123!")
        .await
        .unwrap();
    client
        .complete_link(&mut alice2, &req, "Alice-Password-123!")
        .await
        .unwrap();
    let (alice_key, alice2_key) = (
        alice.ratchet_ref().identity_key(),
        alice2.ratchet_ref().identity_key(),
    );
    let mallory_key = mallory.ratchet_ref().identity_key();

    let mut h = History::new();
    h.pin_contact("alice", &alice_key, true);
    assert_eq!(h.device_resolution_candidate(&alice_key, "alice"), None);
    assert_eq!(
        h.device_resolution_candidate(&alice2_key, "alice"),
        Some("alice".to_string())
    );
    let resolved = client
        .resolve_account_devices(&mut h, "alice")
        .await
        .unwrap();
    assert_eq!(resolved.roster_seq, Some(0));
    assert_eq!(h.device_resolution_candidate(&alice2_key, "alice"), None);
    assert_eq!(h.attribute_device(&alice2_key), alice_key);
    assert_eq!(
        h.device_resolution_candidate(&mallory_key, "alice"),
        Some("alice".to_string())
    );
}
