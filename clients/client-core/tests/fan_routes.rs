//! A fan-out whose relay round trips run before it, apart from its sealing (what lets a
//! shell release its account lock for the network): the routed fan-out reaches every
//! device the fetching one does, and it never waits on the network itself.

use client_core::{Client, History, InboundEvent};
use crypto_core::create_account_with_username;

mod common;
use common::spawn_relay;

#[tokio::test]
async fn a_routed_fan_out_reaches_every_device_and_waits_on_nothing() {
    let (base, ws, _state) = spawn_relay().await;
    let pinned = Client::fetch_kt_pubkey(&base, None).await.unwrap();
    let client = Client::new(&base, &ws, &pinned);

    // Alice on two devices (a primary and a linked one), Bob on one.
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut alice, 5).await.unwrap();
    client.register(&mut bob, 5).await.unwrap();
    let mut alice_hist = History::new();
    let mut bob_hist = History::new();
    let (mut alice2, _) = create_account_with_username("alice", "Device2-Password-99!").unwrap();
    let req = client.create_link_request(&alice2);
    let password = "Alice-Password-123!";
    client
        .authorize_link(&alice, &mut alice_hist, &req, password)
        .await
        .unwrap();
    let linked = client
        .complete_link(&mut alice2, &req, password)
        .await
        .unwrap();
    let mut alice2_hist = linked.history;
    let alice2_mailbox = client.device_mailbox("alice", &req.device_id).unwrap();

    // ── Bob → Alice: no session with either of her devices yet. ──
    let alice_contact = client.add_contact(&mut bob, "alice").await.unwrap();
    let routes = client.fetch_fan_routes("alice", "bob").await.unwrap();
    // Alice's linked device has no session yet: sealing over the routes refuses (it would
    // have to fetch a bundle) instead of waiting on the relay.
    let missing = routes.missing(&client, &bob, &bob_hist.self_device_id());
    assert_eq!(
        missing.len(),
        1,
        "the primary's session came with the contact"
    );
    assert!(client
        .prepare_text_fanout_routed(
            &routes,
            &mut bob,
            &mut bob_hist,
            &alice_contact,
            "too soon",
            None,
            false
        )
        .is_err());
    let fetched = client.fetch_device_bundles(&missing).await;
    assert_eq!(client.install_device_sessions(&mut bob, &fetched), 1);
    let fan = client
        .prepare_text_fanout_routed(
            &routes,
            &mut bob,
            &mut bob_hist,
            &alice_contact,
            "hi both of you",
            None,
            false,
        )
        .unwrap();
    assert_eq!(fan.immediate.len(), 2, "one copy per alice device");
    assert!(fan.deferred.is_empty(), "bob has no other device");
    client.post_envelopes(&fan.immediate).await.unwrap();
    let got = |events: &[InboundEvent], text: &str| {
        events
            .iter()
            .any(|e| matches!(e, InboundEvent::Message { body, .. } if body == text))
    };
    let inbox = client.fetch_inbox(&mut alice).await.unwrap();
    assert!(got(&inbox, "hi both of you"));
    let inbox2 = client
        .fetch_inbox_as(&mut alice2, &alice2_mailbox)
        .await
        .unwrap();
    assert!(got(&inbox2, "hi both of you"));

    // ── Alice's primary → Bob: a copy for Bob, a self-sync for her linked device. ──
    let bob_contact = client.add_contact(&mut alice, "bob").await.unwrap();
    let routes = client.fetch_fan_routes("bob", "alice").await.unwrap();
    let missing = routes.missing(&client, &alice, &alice_hist.self_device_id());
    let fetched = client.fetch_device_bundles(&missing).await;
    client.install_device_sessions(&mut alice, &fetched);
    // Routes are for one conversation only.
    assert!(client
        .prepare_text_fanout_routed(
            &routes,
            &mut alice,
            &mut alice_hist,
            &alice_contact,
            "wrong chat",
            None,
            false
        )
        .is_err());
    let fan = client
        .prepare_text_fanout_routed(
            &routes,
            &mut alice,
            &mut alice_hist,
            &bob_contact,
            "hi bob",
            None,
            false,
        )
        .unwrap();
    assert_eq!(fan.immediate.len(), 1);
    assert_eq!(
        fan.deferred.len(),
        1,
        "the self-sync copy for the linked device"
    );
    client.post_envelopes(&fan.immediate).await.unwrap();
    client.post_envelopes(&fan.deferred).await.unwrap();
    let bob_inbox = client.fetch_inbox(&mut bob).await.unwrap();
    assert!(got(&bob_inbox, "hi bob"));
    let inbox2 = client
        .fetch_inbox_as(&mut alice2, &alice2_mailbox)
        .await
        .unwrap();
    assert!(inbox2
        .iter()
        .any(|e| matches!(e, InboundEvent::SelfSentText { .. })));
    for e in &inbox2 {
        alice2_hist.apply(e);
    }

    // ── A receipt the same way: Bob tells both of Alice's devices. ──
    let routes = client.fetch_fan_routes("alice", "bob").await.unwrap();
    let ids = vec!["some-id".to_string()];
    let fan = client
        .prepare_receipt_fanout_routed(&routes, &mut bob, &mut bob_hist, &alice_contact, ids)
        .unwrap()
        .expect("a receipt to send");
    assert_eq!(fan.immediate.len(), 2);

    // ── The primary-transfer poll's question, without the account. ──
    let alice_hash = alice.identity_hash().as_str().to_string();
    assert!(client
        .still_bound_to(&alice_hash, &alice.ratchet_ref().identity_key())
        .await
        .unwrap());
    assert!(!client
        .still_bound_to(&alice_hash, &alice2.ratchet_ref().identity_key())
        .await
        .unwrap());
}

/// The key check a chat opens with, split so the account is needed only to start the
/// session: unchanged, changed, first contact.
#[tokio::test]
async fn a_contact_check_without_the_account() {
    use client_core::{ContactCheck, ContactOutcome};
    let (base, ws, _state) = spawn_relay().await;
    let pinned = Client::fetch_kt_pubkey(&base, None).await.unwrap();
    let client = Client::new(&base, &ws, &pinned);
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut alice, 5).await.unwrap();
    client.register(&mut bob, 5).await.unwrap();
    let me = alice.ratchet_ref().identity_key();
    let bob_key = bob.ratchet_ref().identity_key();

    // First contact: a session to start.
    let check = client.check_contact(&me, "bob", None, false).await.unwrap();
    assert!(matches!(check, ContactCheck::Start { first: true, .. }));
    let outcome = client.finish_contact_check(&mut alice, check).unwrap();
    assert!(matches!(outcome, ContactOutcome::New(ref c) if c.identity_key == bob_key));
    assert!(alice.ratchet_ref().has_session(&bob_key));

    // Known key, live session: nothing to start, nothing fetched but the proof.
    let check = client
        .check_contact(&me, "bob", Some(&bob_key), true)
        .await
        .unwrap();
    assert!(matches!(
        check,
        ContactCheck::Done(ContactOutcome::Unchanged(_))
    ));

    // Known key, no session (as read before the check): a session to start; one that came
    // up in the meantime is kept.
    let check = client
        .check_contact(&me, "bob", Some(&bob_key), false)
        .await
        .unwrap();
    assert!(matches!(check, ContactCheck::Start { first: false, .. }));
    let outcome = client.finish_contact_check(&mut alice, check).unwrap();
    assert!(matches!(outcome, ContactOutcome::Unchanged(ref c) if c.identity_key == bob_key));

    // A pinned key that is not the published one.
    let check = client
        .check_contact(&me, "bob", Some(&me), false)
        .await
        .unwrap();
    assert!(matches!(
        check,
        ContactCheck::Done(ContactOutcome::KeyChanged { .. })
    ));
}
