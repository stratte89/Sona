//! A relay that refuses for rate (`429`) is saying "later": chat traffic is sent again, as
//! the same envelope, once it admits us; ephemeral traffic holds back meanwhile; and the KT
//! resolves a message needs are reused for a few seconds — never past that, never past a
//! change this client made itself, never past the local pin's rollback rule.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use client_core::{Client, History, InboundEvent};
use crypto_core::create_account_with_username;
use server::{app, AppState};

/// What the stand-in in front of the real relay refuses and counts.
#[derive(Default)]
struct Gate {
    /// `/v1/messages` posts still to refuse, and KT binding reads still to refuse.
    refuse_posts: AtomicUsize,
    refuse_proofs: AtomicUsize,
    /// The ids of every post that reached the gate, refused or not, in order.
    post_ids: Mutex<Vec<String>>,
    proof_reads: AtomicUsize,
    roster_reads: AtomicUsize,
    head_reads: AtomicUsize,
}

fn refusal() -> Response {
    (
        axum::http::StatusCode::TOO_MANY_REQUESTS,
        [(axum::http::header::RETRY_AFTER, "1")],
        "rate limited",
    )
        .into_response()
}

fn take_one(n: &AtomicUsize) -> bool {
    n.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok()
}

/// The real relay, behind a gate that refuses (and counts) what the test asks it to.
async fn spawn_gated_relay(gate: Arc<Gate>) -> (String, String) {
    let state = AppState::default();
    let router = app(state).layer(axum::middleware::from_fn(
        move |req: Request, next: Next| {
            let gate = gate.clone();
            async move {
                let path = req.uri().path().to_string();
                if req.method() == axum::http::Method::POST && path == "/v1/messages" {
                    let (parts, body) = req.into_parts();
                    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    let id = v["msg_id"].as_str().unwrap_or_default().to_string();
                    gate.post_ids.lock().unwrap().push(id);
                    if take_one(&gate.refuse_posts) {
                        return refusal();
                    }
                    return next
                        .run(Request::from_parts(parts, Body::from(bytes)))
                        .await;
                }
                if path.starts_with("/v1/kt/proof/") {
                    gate.proof_reads.fetch_add(1, Ordering::SeqCst);
                    if take_one(&gate.refuse_proofs) {
                        return refusal();
                    }
                }
                if path.starts_with("/v1/kt/roster/") {
                    gate.roster_reads.fetch_add(1, Ordering::SeqCst);
                }
                if path == "/v1/kt/sth" {
                    gate.head_reads.fetch_add(1, Ordering::SeqCst);
                }
                next.run(req).await
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service())
            .await
            .unwrap();
    });
    (format!("http://{addr}"), format!("ws://{addr}/v1/ws"))
}

async fn client_for(base: &str, ws: &str) -> Client {
    let pinned = Client::fetch_kt_pubkey(base, None).await.unwrap();
    Client::new(base, ws, &pinned)
}

#[tokio::test]
async fn a_message_refused_for_rate_is_sent_again_and_delivered_once() {
    let gate = Arc::new(Gate::default());
    let (base, ws) = spawn_gated_relay(gate.clone()).await;
    let client = client_for(&base, &ws).await;
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut alice, 5).await.unwrap();
    client.register(&mut bob, 5).await.unwrap();
    let bob_contact = client.add_contact(&mut alice, "bob").await.unwrap();

    let prepared = client
        .prepare_message(&mut alice, &bob_contact, "said once")
        .unwrap();
    gate.refuse_posts.store(2, Ordering::SeqCst);
    gate.post_ids.lock().unwrap().clear();
    client
        .post_envelope_patient(&prepared.envelope)
        .await
        .expect("refusals for rate are waited out");

    // Three tries, all the same sealed envelope.
    let ids = gate.post_ids.lock().unwrap().clone();
    assert_eq!(ids.len(), 3);
    assert!(ids.iter().all(|id| *id == prepared.envelope.msg_id));
    // And it arrived once.
    let inbox = client.fetch_inbox(&mut bob).await.unwrap();
    let got: Vec<&str> = inbox
        .iter()
        .filter_map(|e| match e {
            InboundEvent::Message { body, .. } => Some(body.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(got, vec!["said once"]);
}

#[tokio::test]
async fn a_refusal_holds_ephemeral_traffic_back_until_the_relay_admits_again() {
    let gate = Arc::new(Gate::default());
    let (base, ws) = spawn_gated_relay(gate.clone()).await;
    let client = client_for(&base, &ws).await;
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut alice, 5).await.unwrap();
    client.register(&mut bob, 5).await.unwrap();
    let bob_contact = client.add_contact(&mut alice, "bob").await.unwrap();
    assert!(!client.under_rate_pressure());

    // An impatient post (what calls use) fails at once — and says why.
    gate.refuse_posts.store(1, Ordering::SeqCst);
    let prepared = client
        .prepare_message(&mut alice, &bob_contact, "x")
        .unwrap();
    let err = client.post_envelope(&prepared.envelope).await.unwrap_err();
    assert!(err.is_rate_limited());
    // The relay said one second: until then, typing should stay home.
    assert!(client.under_rate_pressure());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!client.under_rate_pressure());
}

#[tokio::test]
async fn kt_resolves_are_reused_within_a_burst_and_not_beyond() {
    let gate = Arc::new(Gate::default());
    let (base, ws) = spawn_gated_relay(gate.clone()).await;
    let client = client_for(&base, &ws).await;
    // Long enough that a slow machine finishes the burst inside it.
    client.set_route_reuse(Duration::from_secs(600));
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut alice, 5).await.unwrap();
    client.register(&mut bob, 5).await.unwrap();
    let bob_contact = client.add_contact(&mut alice, "bob").await.unwrap();
    let mut hist = History::new();
    let reads = || {
        (
            gate.proof_reads.load(Ordering::SeqCst),
            gate.roster_reads.load(Ordering::SeqCst),
        )
    };

    let before = reads();
    for i in 0..5 {
        client
            .prepare_text_fanout(
                &mut alice,
                &mut hist,
                &bob_contact,
                &format!("m{i}"),
                None,
                false,
            )
            .await
            .unwrap();
    }
    // Five messages, one resolve of each account: two binding and two roster reads.
    assert_eq!(reads(), (before.0 + 2, before.1 + 2));

    // Past the reuse window every message resolves afresh again.
    client.set_route_reuse(Duration::from_millis(200));
    tokio::time::sleep(Duration::from_millis(300)).await;
    client
        .prepare_text_fanout(&mut alice, &mut hist, &bob_contact, "later", None, false)
        .await
        .unwrap();
    assert_eq!(reads(), (before.0 + 4, before.1 + 4));
}

#[tokio::test]
async fn a_change_is_seen_once_the_reuse_is_over_and_at_once_when_ours() {
    let gate = Arc::new(Gate::default());
    let (base, ws) = spawn_gated_relay(gate.clone()).await;
    // Bob and Alice on clients of their own, as on two machines.
    let bobs = client_for(&base, &ws).await;
    let alices = client_for(&base, &ws).await;
    bobs.set_route_reuse(Duration::from_millis(800));
    alices.set_route_reuse(Duration::from_secs(600));
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    alices.register(&mut alice, 5).await.unwrap();
    bobs.register(&mut bob, 5).await.unwrap();
    let alice_contact = bobs.add_contact(&mut bob, "alice").await.unwrap();
    let bob_contact = alices.add_contact(&mut alice, "bob").await.unwrap();
    let (mut bob_hist, mut alice_hist) = (History::new(), History::new());

    let fan = bobs
        .prepare_text_fanout(&mut bob, &mut bob_hist, &alice_contact, "1", None, false)
        .await
        .unwrap();
    assert_eq!(fan.immediate.len(), 1);
    let own = alices
        .prepare_text_fanout(&mut alice, &mut alice_hist, &bob_contact, "a", None, false)
        .await
        .unwrap();
    assert!(own.deferred.is_empty(), "alice has one device");

    // Alice links a second device.
    let (mut alice2, _) = create_account_with_username("alice", "Device2-Password-99!").unwrap();
    let req = alices.create_link_request(&alice2);
    alices
        .authorize_link(&alice, &mut alice_hist, &req, "Alice-Password-123!")
        .await
        .unwrap();
    alices
        .complete_link(&mut alice2, &req, "Alice-Password-123!")
        .await
        .unwrap();

    // Her own client published the change: nothing it resolved before stands in for it,
    // however long its reuse — her next message self-syncs to the new device at once.
    let own = alices
        .prepare_text_fanout(&mut alice, &mut alice_hist, &bob_contact, "b", None, false)
        .await
        .unwrap();
    assert_eq!(own.deferred.len(), 1, "a copy for the new device");

    // Bob's reused resolve stands for at most its window, and then the new device is in.
    tokio::time::sleep(Duration::from_millis(900)).await;
    let fan = bobs
        .prepare_text_fanout(&mut bob, &mut bob_hist, &alice_contact, "2", None, false)
        .await
        .unwrap();
    assert_eq!(fan.immediate.len(), 2, "one copy per alice device");
}

#[tokio::test]
async fn a_reused_resolve_never_rolls_back_the_pin() {
    let gate = Arc::new(Gate::default());
    let (base, ws) = spawn_gated_relay(gate.clone()).await;
    let client = client_for(&base, &ws).await;
    client.set_route_reuse(Duration::from_secs(600));
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut alice, 3).await.unwrap();
    client.register(&mut bob, 3).await.unwrap();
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
    let alice_contact = client.add_contact(&mut bob, "alice").await.unwrap();
    let mut bob_hist = History::new();
    client
        .prepare_text_fanout(&mut bob, &mut bob_hist, &alice_contact, "1", None, false)
        .await
        .unwrap();
    // Bob's pin moves past what is reused (as when the relay serves an older epoch than one
    // already seen): the reused answer is refused like a fresh one, and the send fails
    // closed instead of sealing to the older roster.
    let pin = bob_hist.pinned_roster("alice").unwrap().clone();
    bob_hist
        .pin_roster(
            "alice",
            pin.binding_seq,
            5,
            &pin.primary_key,
            pin.devices.clone(),
        )
        .unwrap();
    match client
        .prepare_text_fanout(&mut bob, &mut bob_hist, &alice_contact, "2", None, false)
        .await
    {
        Err(client_core::ClientError::RosterRollback(_)) => {}
        other => panic!(
            "expected a rollback refusal, got {:?}",
            other.map(|f| f.msg_id)
        ),
    }
}

#[tokio::test]
async fn kt_refusals_before_a_send_are_waited_out_with_no_lock_held() {
    let gate = Arc::new(Gate::default());
    let (base, ws) = spawn_gated_relay(gate.clone()).await;
    let client = client_for(&base, &ws).await;
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut alice, 5).await.unwrap();
    client.register(&mut bob, 5).await.unwrap();
    let bob_contact = client.add_contact(&mut alice, "bob").await.unwrap();

    // The relay refuses the first two binding reads; the off-lock warm waits them out.
    gate.refuse_proofs.store(2, Ordering::SeqCst);
    client
        .warm_routes_patiently(&["bob".to_string(), "alice".to_string()])
        .await;
    assert_eq!(gate.refuse_proofs.load(Ordering::SeqCst), 0);
    // The sealing then asks the relay nothing.
    let before = gate.proof_reads.load(Ordering::SeqCst);
    let mut hist = History::new();
    let fan = client
        .prepare_text_fanout(&mut alice, &mut hist, &bob_contact, "hi", None, false)
        .await
        .unwrap();
    assert_eq!(fan.immediate.len(), 1);
    assert_eq!(gate.proof_reads.load(Ordering::SeqCst), before);
}

#[tokio::test]
async fn a_post_that_waits_is_not_overtaken_by_later_ones_to_the_same_device() {
    let gate = Arc::new(Gate::default());
    let (base, ws) = spawn_gated_relay(gate.clone()).await;
    let client = Arc::new(client_for(&base, &ws).await);
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut alice, 5).await.unwrap();
    client.register(&mut bob, 5).await.unwrap();
    let bob_contact = client.add_contact(&mut alice, "bob").await.unwrap();
    let first = client
        .prepare_message(&mut alice, &bob_contact, "first")
        .unwrap();
    let receipt = client
        .prepare_receipt(&mut alice, &bob_contact, vec!["x".into()], false)
        .unwrap()
        .unwrap();

    gate.post_ids.lock().unwrap().clear();
    gate.refuse_posts.store(1, Ordering::SeqCst);
    let waiting = {
        let (client, env) = (client.clone(), first.envelope.clone());
        tokio::spawn(async move { client.post_envelope_patient(&env).await })
    };
    while gate.refuse_posts.load(Ordering::SeqCst) == 1 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Sealed after the waiting one, on the same session: it goes behind it.
    assert!(client.mailbox_busy(receipt.to.as_str()));
    client.post_envelope_patient(&receipt).await.unwrap();
    waiting.await.unwrap().unwrap();
    let ids = gate.post_ids.lock().unwrap().clone();
    let (a, b) = (first.envelope.msg_id.clone(), receipt.msg_id.clone());
    assert_eq!(ids, vec![a.clone(), a, b]);

    // And both open, in order.
    let opened: Vec<bool> = client
        .fetch_inbox(&mut bob)
        .await
        .unwrap()
        .iter()
        .map(|e| matches!(e, InboundEvent::Message { body, .. } if body == "first"))
        .collect();
    assert_eq!(opened.first(), Some(&true));
}

/// The routed fan-out (rosters fetched with no lock held, sealed under it with no network):
/// its rosters wait out KT refusals, and a burst of messages to one contact costs one
/// resolve of each account (and a look at the log's head per message), until the log moves.
#[tokio::test]
async fn routed_sends_wait_out_kt_refusals_and_reuse_one_resolve_for_a_burst() {
    let gate = Arc::new(Gate::default());
    let (base, ws) = spawn_gated_relay(gate.clone()).await;
    let client = client_for(&base, &ws).await;
    client.set_route_reuse(Duration::from_secs(600));
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut alice, 5).await.unwrap();
    client.register(&mut bob, 5).await.unwrap();
    let bob_contact = client.add_contact(&mut alice, "bob").await.unwrap();
    let mut hist = History::new();
    let reads = || {
        (
            gate.proof_reads.load(Ordering::SeqCst),
            gate.roster_reads.load(Ordering::SeqCst),
        )
    };

    // The first message's rosters: two binding reads refused, waited out.
    gate.refuse_proofs.store(2, Ordering::SeqCst);
    let before = reads();
    for i in 0..5 {
        let routes = client.fetch_fan_routes("bob", "alice").await.unwrap();
        assert_eq!(routes.reused(), i > 0);
        routes.pin(&mut hist).unwrap();
        let fan = client
            .prepare_text_fanout_routed(
                &routes,
                &mut alice,
                &mut hist,
                &bob_contact,
                &format!("m{i}"),
                None,
                false,
            )
            .unwrap();
        assert_eq!(fan.immediate.len(), 1);
    }
    assert_eq!(gate.refuse_proofs.load(Ordering::SeqCst), 0);
    // Five messages, one resolve of each account (and the two refused tries), and one look
    // at the log's head for each message after the first — and one for the first: its
    // resolves waited out refusals, so they were confirmed once more before sealing.
    assert_eq!(reads(), (before.0 + 2 + 2, before.1 + 2));
    assert_eq!(gate.head_reads.load(Ordering::SeqCst), 4 + 1);

    // However long ago: while the log has not moved, the next one still reuses them…
    client.set_route_reuse(Duration::from_millis(200));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(client
        .fetch_fan_routes("bob", "alice")
        .await
        .unwrap()
        .reused());
    assert_eq!(reads(), (before.0 + 4, before.1 + 2));
    // …and once it has (anyone's change: here a new account), both are resolved afresh.
    let (mut carol, _) = create_account_with_username("carol", "Carol-Password-789!").unwrap();
    client.register(&mut carol, 1).await.unwrap();
    let routes = client.fetch_fan_routes("bob", "alice").await.unwrap();
    assert!(!routes.reused());
    assert_eq!(reads(), (before.0 + 6, before.1 + 4));
}

/// A message sealed right after the peer linked a device reaches that device — also when
/// this client resolved the peer a moment before (a kept resolve is reused only while the
/// log is unchanged; one kept by age alone sealed past the new device, which then never got
/// the message). Both ways a message is sealed: over routes fetched off the lock, and under
/// the lock after the off-lock warm.
#[tokio::test]
async fn a_message_right_after_the_peer_links_a_device_reaches_it() {
    let gate = Arc::new(Gate::default());
    let (base, ws) = spawn_gated_relay(gate.clone()).await;
    let bobs = client_for(&base, &ws).await;
    let alices = client_for(&base, &ws).await;
    bobs.set_route_reuse(Duration::from_secs(600));
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    alices.register(&mut alice, 5).await.unwrap();
    bobs.register(&mut bob, 5).await.unwrap();
    let mut alice_hist = History::new();
    let mut bob_hist = History::new();
    let alice_contact = bobs.add_contact(&mut bob, "alice").await.unwrap();
    // Bob writes to Alice (one device): his client keeps both resolves.
    let routes = bobs.fetch_fan_routes("alice", "bob").await.unwrap();
    let fan = bobs
        .prepare_text_fanout_routed(
            &routes,
            &mut bob,
            &mut bob_hist,
            &alice_contact,
            "1",
            None,
            false,
        )
        .unwrap();
    assert_eq!(fan.immediate.len(), 1);

    // Alice links a device on her own client; Bob's next message, a moment later.
    link_device(&alices, &alice, &mut alice_hist, "Device2-Password-99!").await;
    let routes = bobs.fetch_fan_routes("alice", "bob").await.unwrap();
    assert!(!routes.reused(), "the log moved: asked again");
    routes.pin(&mut bob_hist).unwrap();
    let missing = routes.missing(&bobs, &bob, &bob_hist.self_device_id());
    let fetched = bobs.fetch_device_bundles(&missing).await;
    bobs.install_device_sessions(&mut bob, &fetched);
    let fan = bobs
        .prepare_text_fanout_routed(
            &routes,
            &mut bob,
            &mut bob_hist,
            &alice_contact,
            "2",
            None,
            false,
        )
        .unwrap();
    assert_eq!(fan.immediate.len(), 2, "the new device gets it");

    // And a third device, the way a group message or an attachment is sealed: the warm
    // before the lock, then the sealing under it, which asks nothing.
    link_device(&alices, &alice, &mut alice_hist, "Device3-Password-77!").await;
    bobs.warm_routes_patiently(&["alice".to_string(), "bob".to_string()])
        .await;
    let fan = bobs
        .prepare_text_fanout(&mut bob, &mut bob_hist, &alice_contact, "3", None, false)
        .await
        .unwrap();
    assert_eq!(fan.immediate.len(), 3, "the newest device gets it too");
}

/// A reused roster the local pin refuses (the pin moved past it — here, on news from
/// another client, while a read receipt's routes reuse by age) is fetched fresh before
/// anything fails, and the fan-out reaches the device the reused answer did not know. A
/// fresh answer the pin refuses still fails closed.
#[tokio::test]
async fn a_routed_reused_roster_the_pin_refuses_is_fetched_fresh_and_fails_closed_only_then() {
    let gate = Arc::new(Gate::default());
    let (base, ws) = spawn_gated_relay(gate.clone()).await;
    // Bob's client, and Alice's (as on another machine: her link does not touch Bob's reuse).
    let bobs = client_for(&base, &ws).await;
    let alices = client_for(&base, &ws).await;
    bobs.set_route_reuse(Duration::from_secs(600));
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    alices.register(&mut alice, 5).await.unwrap();
    bobs.register(&mut bob, 5).await.unwrap();
    let mut alice_hist = History::new();
    let mut bob_hist = History::new();
    // Alice publishes a roster (her first linked device), and Bob's client resolves it.
    link_device(&alices, &alice, &mut alice_hist, "Device2-Password-99!").await;
    let alice_contact = bobs.add_contact(&mut bob, "alice").await.unwrap();
    let routes = bobs.fetch_fan_routes("alice", "bob").await.unwrap();
    routes.pin(&mut bob_hist).unwrap();

    // Alice links a third device; Bob's pin learns the new epoch from elsewhere (a fresh
    // resolve on another client), while his own client still holds the older answer.
    link_device(&alices, &alice, &mut alice_hist, "Device3-Password-77!").await;
    let newer = client_for(&base, &ws).await;
    newer
        .resolve_account_devices(&mut bob_hist, "alice")
        .await
        .unwrap();

    // A read receipt's routes reuse a kept resolve by age alone: the older answer.
    let routes = bobs.fetch_receipt_routes("alice", "bob").await.unwrap();
    assert!(routes.reused());
    assert!(matches!(
        routes.pin(&mut bob_hist),
        Err(client_core::ClientError::RosterRollback(_))
    ));
    let routes = bobs.fetch_fan_routes_fresh("alice", "bob").await.unwrap();
    assert!(!routes.reused());
    routes.pin(&mut bob_hist).unwrap();
    let missing = routes.missing(&bobs, &bob, &bob_hist.self_device_id());
    let fetched = bobs.fetch_device_bundles(&missing).await;
    bobs.install_device_sessions(&mut bob, &fetched);
    let fan = bobs
        .prepare_text_fanout_routed(
            &routes,
            &mut bob,
            &mut bob_hist,
            &alice_contact,
            "to all three",
            None,
            false,
        )
        .unwrap();
    assert_eq!(fan.immediate.len(), 3, "one copy per alice device");
    // And the fresh answer replaced the reused one: the next send reuses it.
    assert!(bobs
        .fetch_fan_routes("alice", "bob")
        .await
        .unwrap()
        .reused());

    // A pin past what the relay serves now (as when it serves an older epoch than one
    // already seen): the fresh answer is refused too, and the sealing fails closed.
    let pin = bob_hist.pinned_roster("alice").unwrap().clone();
    bob_hist
        .pin_roster(
            "alice",
            pin.binding_seq,
            pin.seq + 5,
            &pin.primary_key,
            pin.devices.clone(),
        )
        .unwrap();
    let fresh = bobs.fetch_fan_routes_fresh("alice", "bob").await.unwrap();
    assert!(fresh.pin(&mut bob_hist).is_err());
    assert!(matches!(
        bobs.prepare_text_fanout_routed(
            &fresh,
            &mut bob,
            &mut bob_hist,
            &alice_contact,
            "never sealed",
            None,
            false,
        ),
        Err(client_core::ClientError::RosterRollback(_))
    ));
}

/// A batch takes its places in its mailboxes' lines at once, in order — not as request
/// slots free up: a batch larger than the slots, waiting out a refusal, is not overtaken at
/// its last mailbox by a post made after it (an envelope that arrives after too much of its
/// session's later traffic can no longer be opened).
#[tokio::test]
async fn a_batch_is_in_line_at_every_mailbox_before_a_later_post() {
    let gate = Arc::new(Gate::default());
    let (base, ws) = spawn_gated_relay(gate.clone()).await;
    let client = Arc::new(client_for(&base, &ws).await);
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut alice, 5).await.unwrap();
    client.register(&mut bob, 5).await.unwrap();
    let bob_contact = client.add_contact(&mut alice, "bob").await.unwrap();
    let sealed = client
        .prepare_message(&mut alice, &bob_contact, "x")
        .unwrap()
        .envelope;
    let to = |mailbox: &str, id: &str| {
        let mut env = sealed.clone();
        env.to = protocol_types::IdentityHash::from_identifier(mailbox);
        env.msg_id = id.into();
        env
    };
    // Nine copies to nine devices (more than the batch's request slots); the first eight
    // posts are refused for a second.
    let batch: Vec<_> = (0..9)
        .map(|i| to(&format!("dev{i}"), &format!("copy{i}")))
        .collect();
    gate.post_ids.lock().unwrap().clear();
    gate.refuse_posts.store(8, Ordering::SeqCst);
    let fanned = {
        let (client, batch) = (client.clone(), batch.clone());
        tokio::spawn(async move { client.post_envelopes_patient(&batch).await })
    };
    while gate.refuse_posts.load(Ordering::SeqCst) > 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Sealed after the batch, to the last copy's device.
    client
        .post_envelope_patient(&to("dev8", "later"))
        .await
        .unwrap();
    fanned.await.unwrap().unwrap();
    let ids = gate.post_ids.lock().unwrap().clone();
    let at = |id: &str| ids.iter().position(|i| i == id).unwrap();
    assert!(at("copy8") < at("later"), "{ids:?}");
}

/// Our own devices' copies of a group message go only once the members' are in — holding
/// their places in line meanwhile, so what is sealed after them to the same device waits
/// behind them; and they are not posted at all if a member's copy failed.
#[tokio::test]
async fn then_copies_wait_for_the_first_in_their_place_and_go_only_if_it_went() {
    let gate = Arc::new(Gate::default());
    let (base, ws) = spawn_gated_relay(gate.clone()).await;
    let client = Arc::new(client_for(&base, &ws).await);
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut alice, 5).await.unwrap();
    client.register(&mut bob, 5).await.unwrap();
    let bob_contact = client.add_contact(&mut alice, "bob").await.unwrap();
    let sealed = client
        .prepare_message(&mut alice, &bob_contact, "x")
        .unwrap()
        .envelope;
    let to = |mailbox: &str, id: &str| {
        let mut env = sealed.clone();
        env.to = protocol_types::IdentityHash::from_identifier(mailbox);
        env.msg_id = id.into();
        env
    };

    // The member's copy is refused once; ours waits for it, in its place.
    gate.post_ids.lock().unwrap().clear();
    gate.refuse_posts.store(1, Ordering::SeqCst);
    let sent = {
        let client = client.clone();
        let (member, own) = (to("member", "member-copy"), to("mine", "own-copy"));
        tokio::spawn(async move { client.post_envelopes_patient_then(&[member], &[own]).await })
    };
    while gate.refuse_posts.load(Ordering::SeqCst) > 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(client.mailbox_busy(to("mine", "").to.as_str()));
    client
        .post_envelope_patient(&to("mine", "later"))
        .await
        .unwrap();
    sent.await.unwrap().unwrap();
    let ids = gate.post_ids.lock().unwrap().clone();
    assert_eq!(ids, vec!["member-copy", "member-copy", "own-copy", "later"]);

    // A member's copy that fails: ours is never posted, and the failure is reported.
    gate.post_ids.lock().unwrap().clear();
    let mut too_big = to("member", "member-too-big");
    too_big.ciphertext = "x".repeat(70 * 1024);
    let err = client
        .post_envelopes_patient_then(&[too_big], &[to("mine", "own-unsent")])
        .await
        .unwrap_err();
    assert!(!err.is_rate_limited());
    let ids = gate.post_ids.lock().unwrap().clone();
    assert!(!ids.iter().any(|i| i == "own-unsent"), "{ids:?}");
}

/// A client replaced while one of its posts waits out a refusal (another relay, a proxy
/// turned on) gives that post up before its next try: nothing goes out the old way.
#[tokio::test]
async fn a_retired_client_gives_up_a_waiting_post_before_its_next_try() {
    let gate = Arc::new(Gate::default());
    let (base, ws) = spawn_gated_relay(gate.clone()).await;
    let client = Arc::new(client_for(&base, &ws).await);
    let (mut alice, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut bob, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut alice, 5).await.unwrap();
    client.register(&mut bob, 5).await.unwrap();
    let bob_contact = client.add_contact(&mut alice, "bob").await.unwrap();
    let prepared = client
        .prepare_message(&mut alice, &bob_contact, "never")
        .unwrap();
    gate.post_ids.lock().unwrap().clear();
    gate.refuse_posts.store(1, Ordering::SeqCst);
    let waiting = {
        let (client, env) = (client.clone(), prepared.envelope.clone());
        tokio::spawn(async move { client.post_envelope_patient(&env).await })
    };
    while gate.refuse_posts.load(Ordering::SeqCst) == 1 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    client.retire();
    let outcome = tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("it came back")
        .unwrap();
    assert!(outcome.is_err(), "not sent");
    assert_eq!(gate.post_ids.lock().unwrap().len(), 1, "no second try");
}

/// Link another device to Alice's account (her primary's password is "Alice-Password-123!").
async fn link_device(
    client: &Client,
    alice: &crypto_core::Account,
    alice_hist: &mut History,
    device_password: &str,
) {
    let (mut device, _) = create_account_with_username("alice", device_password).unwrap();
    let req = client.create_link_request(&device);
    client
        .authorize_link(alice, alice_hist, &req, "Alice-Password-123!")
        .await
        .unwrap();
    client
        .complete_link(&mut device, &req, "Alice-Password-123!")
        .await
        .unwrap();
}
