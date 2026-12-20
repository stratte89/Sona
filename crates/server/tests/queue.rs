//! The message queue under concurrent load, through the real server: many senders, sockets
//! that connect before and while they send, recipients that ack as they go and ones that do
//! not. Every socket gets every message exactly once, each sender's messages in the order it
//! sent them, and in the order the relay queued them; the database a restart would read
//! holds exactly the unacknowledged messages, in that same order.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use crypto_core::ratchet::RatchetEngine;
use futures_util::{SinkExt, StreamExt};
use kt_log::{KtEntry, KtLog};
use protocol_types::{Envelope, IdentityHash, PayloadKind, WakeClass};
use rand::RngCore;
use serde_json::{json, Value};
use server::{app, AppState, Config, Db};
use tokio_tungstenite::tungstenite::Message as Ws;
use tower::ServiceExt;

const KEY: [u8; 32] = [4u8; 32];
const SENDERS: usize = 4;
const EACH: usize = 40;

fn temp_db_path() -> String {
    let mut n = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut n);
    let hex: String = n.iter().map(|b| format!("{b:02x}")).collect();
    std::env::temp_dir()
        .join(format!("sc-queue-{hex}.sqlite"))
        .to_string_lossy()
        .into_owned()
}

/// A fresh client address per request, so no per-client limiter answers 429.
fn ip() -> String {
    static N: AtomicUsize = AtomicUsize::new(1);
    let n = N.fetch_add(1, Ordering::Relaxed);
    format!("10.{}.{}.{}", (n >> 16) & 255, (n >> 8) & 255, n & 255)
}

async fn call(state: &AppState, req: Request<Body>) -> (StatusCode, Value) {
    let resp = app(state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn post(uri: &str, body: String) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("x-real-ip", ip())
        .body(Body::from(body))
        .unwrap()
}

async fn register(state: &AppState, name: &str) -> (RatchetEngine, String) {
    let mut engine = RatchetEngine::new();
    let hash = IdentityHash::from_identifier(name).as_str().to_string();
    let entry = KtEntry::new_claim(
        hash.clone(),
        engine.identity_key(),
        engine.signing_key(),
        100,
        |p| engine.sign(p),
    );
    let otks = engine.generate_one_time_keys(2);
    let body = json!({ "entry": entry, "one_time_keys": otks }).to_string();
    let (status, _) = call(state, post("/v1/register", body)).await;
    assert_eq!(status, StatusCode::OK);
    (engine, hash)
}

/// Connect `hash`'s delivery socket and collect the message ids it is handed, acking each
/// one if `ack`, until `want` distinct ones arrived (or the deadline). Duplicates are kept,
/// so the caller can see them.
async fn receive(
    state: AppState,
    addr: std::net::SocketAddr,
    engine: RatchetEngine,
    hash: String,
    ack: bool,
    want: usize,
) -> Vec<String> {
    let req = Request::builder()
        .uri(format!("/v1/challenge?hash={hash}"))
        .header("x-real-ip", ip())
        .body(Body::empty())
        .unwrap();
    let (_, challenge) = call(&state, req).await;
    let nonce = challenge["nonce"].as_str().unwrap().to_string();
    let sig = engine.sign(&protocol_types::ws_auth_signing_message(&hash, &nonce));
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/v1/ws"))
        .await
        .unwrap();
    let auth = json!({ "type": "auth", "hash": hash, "nonce": nonce, "signature": sig });
    ws.send(Ws::Text(auth.to_string())).await.unwrap();
    let mut got: Vec<String> = Vec::new();
    let mut distinct = std::collections::HashSet::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while distinct.len() < want {
        let frame = tokio::time::timeout_at(deadline, ws.next())
            .await
            .expect("every message reaches the socket in time")
            .expect("the socket stays open")
            .unwrap();
        let Ws::Text(t) = frame else { continue };
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["type"] != "message" {
            continue;
        }
        let env: Envelope = serde_json::from_value(v["envelope"].clone()).unwrap();
        if ack {
            let frame = json!({ "type": "ack", "msg_id": env.msg_id });
            ws.send(Ws::Text(frame.to_string())).await.unwrap();
        }
        distinct.insert(env.msg_id.clone());
        got.push(env.msg_id);
    }
    // Anything after the last expected message is a duplicate; give it a moment to show.
    while let Ok(Some(Ok(Ws::Text(t)))) =
        tokio::time::timeout(Duration::from_millis(300), ws.next()).await
    {
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["type"] == "message" {
            got.push(v["envelope"]["msg_id"].as_str().unwrap().to_string());
        }
    }
    got
}

/// What a restart would load for `hash`, in its reload order.
fn on_disk(path: &str, hash: &str) -> Vec<String> {
    let to = IdentityHash::from_hex(hash).unwrap();
    Db::open(path, &KEY)
        .unwrap()
        .load_messages(1)
        .unwrap()
        .into_iter()
        .filter(|e| e.to == to)
        .map(|e| e.msg_id)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_senders_sockets_and_acks_lose_double_and_reorder_nothing() {
    let path = temp_db_path();
    let state = AppState::persistent(
        Config::default(),
        KtLog::generate(),
        Db::open(&path, &KEY).unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let serve = state.clone();
    tokio::spawn(async move {
        axum::serve(listener, app(serve).into_make_service())
            .await
            .unwrap();
    });

    // (name, acks?, connects only once half the messages are sent?)
    let recipients = [
        ("q-early-keeps", false, false),
        ("q-early-acks", true, false),
        ("q-late-keeps", false, true),
        ("q-late-acks", true, true),
    ];
    let total = recipients.len() * SENDERS * EACH;
    let sent = Arc::new(AtomicUsize::new(0));
    let half = Arc::new(tokio::sync::Notify::new());
    let mut receivers = Vec::new();
    let mut hashes = Vec::new();
    for (name, ack, late) in recipients {
        let (engine, hash) = register(&state, name).await;
        hashes.push(hash.clone());
        let (state, half) = (state.clone(), half.clone());
        let (sent, want) = (sent.clone(), SENDERS * EACH);
        receivers.push(tokio::spawn(async move {
            if late {
                let notified = half.notified();
                if sent.load(Ordering::SeqCst) < total / 2 {
                    notified.await;
                }
            }
            receive(state, addr, engine, hash, ack, want).await
        }));
    }
    // Let the early sockets connect before the first send.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut senders = Vec::new();
    for hash in &hashes {
        for s in 0..SENDERS {
            let (state, hash) = (state.clone(), hash.clone());
            let (sent, half) = (sent.clone(), half.clone());
            senders.push(tokio::spawn(async move {
                for i in 0..EACH {
                    let env = Envelope {
                        to: IdentityHash::from_hex(&hash).unwrap(),
                        ciphertext: format!("c-{s}-{i}"),
                        kind: PayloadKind::Message,
                        msg_id: format!("s{s}-{i:03}"),
                        expires_at: None,
                        wake: WakeClass::None,
                        raw_identifier: None,
                    };
                    let body = serde_json::to_string(&env).unwrap();
                    let (status, _) = call(&state, post("/v1/messages", body)).await;
                    assert_eq!(status, StatusCode::ACCEPTED);
                    if sent.fetch_add(1, Ordering::SeqCst) + 1 == total / 2 {
                        half.notify_waiters();
                    }
                }
            }));
        }
    }
    for s in senders {
        s.await.unwrap();
    }

    for (((name, ack, _), hash), receiver) in recipients.iter().zip(&hashes).zip(receivers) {
        let got = receiver.await.unwrap();
        // Exactly once each.
        let mut sorted = got.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), got.len(), "{name}: a message arrived twice");
        assert_eq!(got.len(), SENDERS * EACH, "{name}: a message was lost");
        // Each sender's messages in the order it sent them.
        for s in 0..SENDERS {
            let mine: Vec<_> = got
                .iter()
                .filter(|id| id.starts_with(&format!("s{s}-")))
                .collect();
            let mut ordered = mine.clone();
            ordered.sort();
            assert_eq!(mine, ordered, "{name}: sender {s}'s messages reordered");
        }
        let to = IdentityHash::from_hex(hash).unwrap();
        if *ack {
            // Acks are not waited for; they land shortly.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            while !on_disk(&path, hash).is_empty() || state.lock_inner().store.depth(&to) > 0 {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{name}: acked messages are still held"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        } else {
            // The socket's order is the queue's order, in memory and on disk.
            let held: Vec<String> = state
                .lock_inner()
                .store
                .fetch(&to, server::state::now())
                .into_iter()
                .map(|e| e.msg_id)
                .collect();
            assert_eq!(got, held, "{name}: the socket's order is not the queue's");
            assert_eq!(
                on_disk(&path, hash),
                held,
                "{name}: the disk's order differs"
            );
        }
    }
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
}

/// An ack deletes a row only for a message the relay holds. An account flooding its own
/// socket with acks for ids it never held used to queue a delete per frame on the queue's
/// writer, ahead of every other sender's message. Seen from the disk: a row the relay does
/// not hold in memory (planted here behind its back) survives a flood of acks naming it and
/// many others, while the real ack of a delivered message still deletes its row, after its
/// insert.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ack_for_a_message_the_relay_does_not_hold_deletes_nothing() {
    let path = temp_db_path();
    let state = AppState::persistent(
        Config::default(),
        KtLog::generate(),
        Db::open(&path, &KEY).unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let serve = state.clone();
    tokio::spawn(async move {
        axum::serve(listener, app(serve).into_make_service())
            .await
            .unwrap();
    });
    let (engine, hash) = register(&state, "q-acks-unheld").await;
    let to = IdentityHash::from_hex(&hash).unwrap();
    let envelope = |id: &str| Envelope {
        to: to.clone(),
        ciphertext: format!("c-{id}"),
        kind: PayloadKind::Message,
        msg_id: id.into(),
        expires_at: None,
        wake: WakeClass::None,
        raw_identifier: None,
    };
    Db::open(&path, &KEY)
        .unwrap()
        .insert_message(&envelope("planted"), Some(u64::MAX / 4))
        .unwrap();

    let real = serde_json::to_string(&envelope("real")).unwrap();
    assert_eq!(
        call(&state, post("/v1/messages", real)).await.0,
        StatusCode::ACCEPTED
    );
    // The socket is handed the real message, acks it — after acks for ids it never held,
    // the planted row's among them.
    let req = Request::builder()
        .uri(format!("/v1/challenge?hash={hash}"))
        .header("x-real-ip", ip())
        .body(Body::empty())
        .unwrap();
    let (_, challenge) = call(&state, req).await;
    let nonce = challenge["nonce"].as_str().unwrap().to_string();
    let sig = engine.sign(&protocol_types::ws_auth_signing_message(&hash, &nonce));
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/v1/ws"))
        .await
        .unwrap();
    let auth = json!({ "type": "auth", "hash": hash, "nonce": nonce, "signature": sig });
    ws.send(Ws::Text(auth.to_string())).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let frame = tokio::time::timeout_at(deadline, ws.next()).await;
        let Ws::Text(t) = frame.expect("handed the message").unwrap().unwrap() else {
            continue;
        };
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["type"] == "message" {
            assert_eq!(v["envelope"]["msg_id"], "real");
            break;
        }
    }
    let mut acks: Vec<String> = (0..2000).map(|i| format!("{i:032x}")).collect();
    acks.insert(1000, "planted".into());
    acks.push("real".into());
    for id in acks {
        let frame = json!({ "type": "ack", "msg_id": id }).to_string();
        ws.send(Ws::Text(frame)).await.unwrap();
    }
    // The real ack was taken (the socket reads its frames in order, so every ack before it
    // was too); a message sent after it is committed after its delete.
    while state.lock_inner().store.depth(&to) > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the ack never landed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let after = serde_json::to_string(&envelope("after")).unwrap();
    assert_eq!(
        call(&state, post("/v1/messages", after)).await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        on_disk(&path, &hash),
        ["planted", "after"],
        "an ack of what the relay does not hold deleted a row, or the real ack did not"
    );
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
}
