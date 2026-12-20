//! Group-call caps, end to end through the real relay and the real ratchet, with the
//! feature switched ON.
//!
//! Its own test binary because the switch is process-wide and read once
//! (`SONA_GROUP_SHARE`): every test here turns it on before anything reads it, and no
//! other binary does, so the rest of the suite runs exactly as a v0.1.68 device would.
//! (The byte-for-byte "off" case and the v0.1.68 reader are pinned in
//! `client-core/src/wire/compat_tests.rs`.)

use client_core::groupshare::{self, GROUP_SHARE_CAP};
use client_core::{Client, History, InboundEvent};
use crypto_core::create_account_with_username;

mod common;
use common::spawn_relay;

fn switch_on() {
    std::env::set_var(groupshare::GROUP_SHARE_ENV, "1");
    assert!(groupshare::enabled(), "read once, after it was set");
}

fn signal_id(byte: u8) -> String {
    format!("{byte:02x}").repeat(16)
}

fn signal_times() -> (u64, u64, u64) {
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    (
        created_at,
        created_at + client_core::callstate::CALL_RING_TIMEOUT_SECS,
        created_at + client_core::callstate::CALL_SIGNAL_TTL_SECS,
    )
}

/// Every group offer from `sender` in `inbox`: (resume, caps).
fn offers_from(inbox: &[InboundEvent], sender: &str) -> Vec<(bool, Vec<String>)> {
    inbox
        .iter()
        .filter_map(|e| match e {
            InboundEvent::GroupCallOfferedV2 {
                sender_identity_key,
                resume,
                caps,
                ..
            } if sender_identity_key == sender => Some((*resume, caps.clone())),
            _ => None,
        })
        .collect()
}

/// A member with two devices and a member with one, in one group call:
///
/// * the ring reaches **both** of the two-device member's devices with the sender's caps —
///   the direct copy and the roster fan copy (`extra_group_call_offer_envelopes_v2`) alike —
///   so whichever device wins the answer already knows them;
/// * the winning device (the linked one here) offers back with **its own** caps, under its
///   own device key: caps are per device, which is how a member's phone and desktop can be
///   two different versions;
/// * both offers of the pair carry caps, so neither side depends on which ticket glare picks;
/// * a re-offer of a dropped leg (`resume`) carries them again.
#[tokio::test]
async fn caps_reach_every_device_and_come_back_from_the_one_that_joins() {
    switch_on();
    let (base, ws, _state) = spawn_relay().await;
    let pinned = Client::fetch_kt_pubkey(&base, None).await.unwrap();
    let client = Client::new(&base, &ws, &pinned);

    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut alice, 5).await.unwrap();
    client.register(&mut bob, 5).await.unwrap();
    let mut alice_hist = History::new();
    let mut bob_hist = History::new();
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
    let alice2_mailbox = client.device_mailbox("alice", &req.device_id).unwrap();
    let _ = client.fetch_inbox(&mut alice).await.unwrap();

    // ── Bob rings the group: alice's primary directly, her linked device by the fan. ──
    let alice_contact = client.add_contact(&mut bob, "alice").await.unwrap();
    client
        .warm_account_routes(&mut bob, &mut bob_hist, "alice")
        .await
        .unwrap();
    let bob_key = bob.ratchet_ref().identity_key();
    let coordinator_reply = client.device_mailbox("bob", "0").unwrap();
    let group_id = "g-caps";
    let instance = signal_id(50);
    let ring_id = signal_id(51);
    let (created_at, ring_expires_at, expires_at) = signal_times();
    let ticket = client_core::call::CallTicket::mint();
    let mut ring = vec![client
        .prepare_group_call_offer_v2(
            &mut bob,
            &alice_contact,
            group_id,
            &instance,
            &ring_id,
            &signal_id(52),
            &ticket.call_id,
            &ticket.key_b64,
            created_at,
            ring_expires_at,
            expires_at,
            "0",
            "bob",
            &bob_key,
            "0",
            &coordinator_reply,
            false,
        )
        .unwrap()];
    ring.append(
        &mut client
            .extra_group_call_offer_envelopes_v2(
                &mut bob,
                &bob_hist,
                &alice_contact,
                group_id,
                &instance,
                &ring_id,
                &signal_id(52),
                &ticket.call_id,
                &ticket.key_b64,
                created_at,
                ring_expires_at,
                expires_at,
                "0",
                "bob",
                &bob_key,
                "0",
                &coordinator_reply,
                false,
            )
            .unwrap(),
    );
    assert_eq!(ring.len(), 2, "the direct copy and one fan copy");
    assert!(client
        .post_envelopes_concurrent(&ring)
        .await
        .iter()
        .all(Result::is_ok));
    let want = vec![GROUP_SHARE_CAP.to_string()];
    let on_primary = client.fetch_inbox(&mut alice).await.unwrap();
    assert_eq!(
        offers_from(&on_primary, &bob_key),
        vec![(false, want.clone())]
    );
    let on_linked = client
        .fetch_inbox_as(&mut alice2, &alice2_mailbox)
        .await
        .unwrap();
    assert_eq!(
        offers_from(&on_linked, &bob_key),
        vec![(false, want.clone())]
    );

    // ── The linked device won alice's answer: it offers bob its own leg, its own caps. ──
    let alice2_key = alice2.ratchet_ref().identity_key();
    assert_ne!(alice2_key, alice.ratchet_ref().identity_key());
    let back = client_core::contact_for("bob", &bob_key);
    let ticket_back = client_core::call::CallTicket::mint();
    let offer_back = client
        .prepare_group_call_offer_v2(
            &mut alice2,
            &back,
            group_id,
            &instance,
            &ring_id,
            &signal_id(53),
            &ticket_back.call_id,
            &ticket_back.key_b64,
            created_at,
            ring_expires_at,
            expires_at,
            &req.device_id,
            "bob",
            &bob_key,
            "0",
            &coordinator_reply,
            false,
        )
        .unwrap();
    client.post_envelope(&offer_back).await.unwrap();
    let on_bob = client.fetch_inbox(&mut bob).await.unwrap();
    assert_eq!(
        offers_from(&on_bob, &alice2_key),
        vec![(false, want.clone())],
        "learnt under the joining device's own key"
    );
    assert!(offers_from(&on_bob, &alice.ratchet_ref().identity_key()).is_empty());

    // ── The leg drops; its owner re-offers a fresh room. Same caps. ──
    let fresh = client_core::call::CallTicket::mint();
    let resume = client
        .prepare_group_call_offer_v2(
            &mut alice2,
            &back,
            group_id,
            &instance,
            &ring_id,
            &signal_id(54),
            &fresh.call_id,
            &fresh.key_b64,
            created_at,
            ring_expires_at,
            expires_at,
            &req.device_id,
            "bob",
            &bob_key,
            "0",
            &coordinator_reply,
            true,
        )
        .unwrap();
    client.post_envelope(&resume).await.unwrap();
    let on_bob = client.fetch_inbox(&mut bob).await.unwrap();
    assert_eq!(offers_from(&on_bob, &alice2_key), vec![(true, want)]);
}
