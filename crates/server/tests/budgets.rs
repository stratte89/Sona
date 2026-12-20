//! The per-address budgets of the chat surface: `/v1/messages` and the KT reads.
//!
//! Sized from what honest multi-device chatting costs (two people with a phone and a
//! desktop each, behind one home address, a message every two seconds each), while a
//! flood is still refused — and every refusal says when to come back (`Retry-After`).

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use crypto_core::ratchet::RatchetEngine;
use kt_log::KtEntry;
use protocol_types::{Envelope, IdentityHash, PayloadKind};
use serde_json::{json, Value};
use server::state::{KT_READS_PER_MINUTE, MESSAGES_PER_MINUTE, MESSAGE_BYTES_PER_MINUTE};
use server::{app, AppState};
use tower::ServiceExt;

/// Status and `Retry-After` (seconds) of one request.
async fn send(state: &AppState, req: Request<Body>) -> (StatusCode, Option<u64>) {
    let resp = app(state.clone()).oneshot(req).await.unwrap();
    let retry_after = resp
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());
    (resp.status(), retry_after)
}

async fn post_envelope(
    state: &AppState,
    to: &str,
    msg_id: &str,
    size: usize,
) -> (StatusCode, Option<u64>) {
    let env = Envelope {
        to: IdentityHash::from_hex(to).unwrap(),
        ciphertext: "x".repeat(size),
        kind: PayloadKind::Message,
        msg_id: msg_id.to_string(),
        expires_at: None,
        wake: Default::default(),
        raw_identifier: None,
    };
    let req = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_string(&env).unwrap()))
        .unwrap();
    send(state, req).await
}

async fn get(state: &AppState, uri: &str) -> (StatusCode, Option<u64>) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    send(state, req).await
}

async fn register(state: &AppState, account_id: &str) -> String {
    let engine = RatchetEngine::new();
    let hash = IdentityHash::from_identifier(account_id)
        .as_str()
        .to_string();
    let entry = KtEntry::new_claim(
        hash.clone(),
        engine.identity_key(),
        engine.signing_key(),
        100,
        |p| engine.sign(p),
    );
    let body: Value = json!({ "entry": entry, "one_time_keys": [] });
    let req = Request::builder()
        .method("POST")
        .uri("/v1/register")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    assert_eq!(send(state, req).await.0, StatusCode::OK);
    hash
}

fn mailbox(name: &str) -> String {
    IdentityHash::from_identifier(name).as_str().to_string()
}

/// Two people chatting fast behind one address, both with a phone and a desktop: about
/// 720 envelopes a minute in a 1:1 chat (messages, self-sync copies, typing, delivery and
/// read receipts), about 1500 in a group of five; and their KT reads — 0.1.72 clients read
/// the log's head once per message (30 a minute each) and resolve an account again only
/// when the log moved: 240 covers both chatters with every member of a group of five
/// resolved afresh several times a minute, opening chats, the transfer poll and the audit.
/// Not one of them may be refused.
#[tokio::test]
async fn two_fast_multi_device_chatters_behind_one_address_are_never_refused() {
    let state = AppState::default();
    let ana = register(&state, "budget-ana").await;
    let ben = register(&state, "budget-ben").await;
    let boxes = [
        mailbox("budget-ana"),
        mailbox("budget-ben"),
        mailbox("ana-d2"),
        mailbox("ben-d2"),
    ];
    for i in 0..1500 {
        // A sealed text, typing signal or receipt is ~700 bytes of ciphertext; 2 KiB is generous.
        let (status, _) = post_envelope(&state, &boxes[i % 4], &format!("m{i}"), 2048).await;
        assert_eq!(status, StatusCode::ACCEPTED, "envelope {i}");
    }
    for i in 0..120 {
        for hash in [&ana, &ben] {
            let (status, _) = get(&state, &format!("/v1/kt/proof/{hash}")).await;
            assert_eq!(status, StatusCode::OK, "KT read {i}");
        }
    }
}

/// One 0.1.71 device in a fast 1:1 chat re-reads both accounts for every message and read
/// receipt it sends: about 240 KT reads a minute. The budget still covers it.
#[tokio::test]
async fn one_older_client_chatting_fast_is_never_refused_its_kt_reads() {
    let state = AppState::default();
    let ana = register(&state, "budget-old-ana").await;
    let ben = register(&state, "budget-old-ben").await;
    for i in 0..60 {
        for hash in [&ana, &ben] {
            for read in ["proof", "roster"] {
                let (status, _) = get(&state, &format!("/v1/kt/{read}/{hash}")).await;
                assert_ne!(status, StatusCode::TOO_MANY_REQUESTS, "KT read {i}");
            }
        }
    }
}

/// A flood is still refused once the count is spent, and told when the window opens.
#[tokio::test]
async fn an_envelope_flood_is_refused_with_retry_after() {
    let state = AppState::default();
    let to = mailbox("budget-flood");
    for i in 0..MESSAGES_PER_MINUTE {
        let (status, _) = post_envelope(&state, &to, &format!("f{i}"), 16).await;
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "envelope {i} is inside the budget"
        );
    }
    let (status, retry_after) = post_envelope(&state, &to, "over", 16).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let wait = retry_after.expect("a refusal carries Retry-After");
    assert!(
        (1..=60).contains(&wait),
        "Retry-After {wait} is within the window"
    );
}

/// Raising the count did not raise how fast one address fills mailboxes: large envelopes
/// are bounded by bytes, at the old worst case (60 at the body cap a minute).
#[tokio::test]
async fn large_envelopes_are_bounded_by_bytes_as_before() {
    let state = AppState::default();
    let big = 60 * 1024;
    let mut accepted = 0u64;
    let mut refused = None;
    for i in 0..200 {
        let to = mailbox(&format!("budget-big-{i}"));
        match post_envelope(&state, &to, &format!("b{i}"), big).await {
            (StatusCode::ACCEPTED, _) => accepted += 1,
            (StatusCode::TOO_MANY_REQUESTS, retry_after) => {
                refused = retry_after;
                break;
            }
            (other, _) => panic!("unexpected {other}"),
        }
    }
    assert!(
        refused.is_some_and(|w| (1..=60).contains(&w)),
        "refused with Retry-After"
    );
    assert!(accepted * big as u64 <= MESSAGE_BYTES_PER_MINUTE);
    assert!(accepted >= 55, "about the old 60 a minute, got {accepted}");
}

/// The KT reads keep their own budget: a chat that spent its envelopes can still resolve
/// a contact, a KT-read flood is still refused (with Retry-After), and spending it does
/// not stop the messages.
#[tokio::test]
async fn kt_reads_and_envelopes_have_separate_budgets() {
    let state = AppState::default();
    let ana = register(&state, "budget-sep").await;
    let to = mailbox("budget-sep-peer");
    for i in 0..MESSAGES_PER_MINUTE {
        assert_eq!(
            post_envelope(&state, &to, &format!("s{i}"), 16).await.0,
            StatusCode::ACCEPTED
        );
    }
    assert_eq!(
        post_envelope(&state, &to, "over", 16).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        get(&state, &format!("/v1/kt/proof/{ana}")).await.0,
        StatusCode::OK
    );

    let fresh = AppState::default();
    let ben = register(&fresh, "budget-sep-2").await;
    for _ in 1..KT_READS_PER_MINUTE {
        assert_eq!(
            get(&fresh, &format!("/v1/kt/proof/{ben}")).await.0,
            StatusCode::OK
        );
    }
    let (status, retry_after) = get(&fresh, &format!("/v1/kt/roster/{ben}")).await;
    assert_ne!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "the last read inside the budget"
    );
    let (status, retry_after_2) = get(&fresh, "/v1/kt/sth").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(retry_after.is_none());
    assert!(retry_after_2.is_some_and(|w| (1..=60).contains(&w)));
    assert_eq!(
        post_envelope(&fresh, &to, "still-fine", 16).await.0,
        StatusCode::ACCEPTED
    );
}
