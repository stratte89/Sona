//! A queued message's commit, seen from the HTTP surface: while one waits for the disk,
//! nothing else does, and neither it nor a retry of it is answered before it is committed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use protocol_types::{Envelope, IdentityHash, PayloadKind, WakeClass};
use rand::RngCore;
use tower::ServiceExt;

use crate::db::queue::{Hook, Stage};
use crate::{app, AppState, Config, Db};

fn temp_path() -> String {
    let mut n = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut n);
    let hex: String = n.iter().map(|b| format!("{b:02x}")).collect();
    std::env::temp_dir()
        .join(format!("sc-http-queue-{hex}.sqlite"))
        .to_string_lossy()
        .into_owned()
}

fn post(env: &Envelope, ip: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .header("x-real-ip", ip)
        .body(Body::from(serde_json::to_string(env).unwrap()))
        .unwrap()
}

/// The disk stalls on the first commit (the hook holds it there) — the stand-in for the
/// fsync that took seconds on a busy disk. The send waits; a cheap request that takes the
/// state lock is answered meanwhile; a retry of the same message waits too (the relay
/// holds it, but not yet durably), and so does an attachment upload; all are answered
/// once the commit is done.
#[tokio::test]
async fn a_message_waiting_for_the_disk_holds_no_other_request() {
    let path = temp_path();
    let (reached_tx, reached) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let (reached_tx, release_rx) = (Mutex::new(reached_tx), Mutex::new(release_rx));
    let first = AtomicBool::new(true);
    let hook: Hook = Arc::new(move |at, _conn| {
        if at == Stage::BeforeCommit && first.swap(false, Ordering::SeqCst) {
            let _ = reached_tx.lock().unwrap().send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
        }
    });
    let mut db = Db::open(&path, &[6u8; 32]).unwrap();
    db.start_queue_writer_with(Some(hook));
    let state = AppState::persistent(Config::default(), kt_log::KtLog::generate(), db);

    let env = Envelope {
        to: IdentityHash::from_identifier("waiting-recipient"),
        ciphertext: "b3BhcXVl".into(),
        kind: PayloadKind::Message,
        msg_id: "m-1".into(),
        expires_at: None,
        wake: WakeClass::None,
        raw_identifier: None,
    };
    let send = tokio::spawn(app(state.clone()).oneshot(post(&env, "10.0.0.1")));
    tokio::task::spawn_blocking(move || reached.recv_timeout(Duration::from_secs(10)))
        .await
        .unwrap()
        .expect("the writer reached its commit");

    // The commit is stalled. A request that takes the state lock is answered anyway.
    let probe = Request::builder()
        .uri(format!(
            "/v1/keys/count/{}",
            IdentityHash::from_identifier("someone-else").as_str()
        ))
        .header("x-real-ip", "10.0.0.2")
        .body(Body::empty())
        .unwrap();
    let answered = tokio::time::timeout(Duration::from_secs(5), app(state.clone()).oneshot(probe))
        .await
        .expect("a cheap request waited for another request's commit");
    assert_ne!(
        answered.unwrap().status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );

    // A retry of the stalled message is not answered before the message is committed.
    let mut retry = tokio::spawn(app(state.clone()).oneshot(post(&env, "10.0.0.3")));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut retry)
            .await
            .is_err(),
        "a retry was acknowledged before the message was on disk"
    );
    assert!(!send.is_finished(), "acknowledged before the commit");

    // An attachment upload goes the same way: answered after its commit, not before.
    let upload = Request::builder()
        .method("POST")
        .uri("/v1/blobs")
        .header("x-real-ip", "10.0.0.4")
        .body(Body::from(vec![7u8; 4096]))
        .unwrap();
    let mut upload = tokio::spawn(app(state.clone()).oneshot(upload));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut upload)
            .await
            .is_err(),
        "an upload was answered before it was committed"
    );
    // Its bytes count against the storage ceiling while in flight.
    let in_flight = state.lock_inner().db.as_ref().unwrap().storage_bytes();
    assert_eq!(in_flight.unwrap(), 4096);

    release.send(()).unwrap();
    let sent = tokio::time::timeout(Duration::from_secs(10), send)
        .await
        .unwrap();
    assert_eq!(sent.unwrap().unwrap().status(), StatusCode::ACCEPTED);
    let retried = tokio::time::timeout(Duration::from_secs(10), retry)
        .await
        .unwrap();
    assert_eq!(retried.unwrap().unwrap().status(), StatusCode::ACCEPTED);
    assert_eq!(state.lock_inner().store.depth(&env.to), 1, "held once");
    let uploaded = tokio::time::timeout(Duration::from_secs(10), upload).await;
    let uploaded = uploaded.unwrap().unwrap().unwrap();
    assert_eq!(uploaded.status(), StatusCode::OK);
    let body = axum::body::to_bytes(uploaded.into_body(), usize::MAX).await;
    let id: serde_json::Value = serde_json::from_slice(&body.unwrap()).unwrap();
    let download = Request::builder()
        .uri(format!("/v1/blobs/{}", id["blob_id"].as_str().unwrap()))
        .header("x-real-ip", "10.0.0.5")
        .body(Body::empty())
        .unwrap();
    let got = app(state.clone()).oneshot(download).await.unwrap();
    assert_eq!(got.status(), StatusCode::OK, "the committed blob is served");
    let stored = state.lock_inner().db.as_ref().unwrap().storage_bytes();
    assert_eq!(stored.unwrap(), 4096, "counted once after the commit");

    drop(state);
    let reopened = Db::open(&path, &[6u8; 32]).unwrap();
    let held = reopened.load_messages(1).unwrap();
    assert_eq!(held.len(), 1, "on disk once");
    assert_eq!(held[0].msg_id, "m-1");
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
}

/// The writer, held: once `armed`, its next batch stops before its commit until the test
/// lets go (`reached` says when it got there); with `fail`, that batch then fails as on a
/// full disk — the table is gone for its transaction and for its writes made again one by
/// one, and back for the batches after it.
struct Stall {
    armed: Arc<AtomicBool>,
    reached: Option<mpsc::Receiver<()>>,
    release: mpsc::Sender<()>,
}

fn stalled_state(path: &str, fail: bool, armed: bool) -> (AppState, Stall) {
    let (reached_tx, reached) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let (reached_tx, release_rx) = (Mutex::new(reached_tx), Mutex::new(release_rx));
    let armed = Arc::new(AtomicBool::new(armed));
    let (arm, failing) = (armed.clone(), AtomicBool::new(false));
    let hook: Hook = Arc::new(move |at, conn| {
        if at == Stage::BeforeCommit && arm.swap(false, Ordering::SeqCst) {
            let _ = reached_tx.lock().unwrap().send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
            if fail {
                conn.execute_batch("ROLLBACK; ALTER TABLE messages RENAME TO messages_gone;")
                    .unwrap();
                failing.store(true, Ordering::SeqCst);
            }
        }
        if at == Stage::AfterCommit && failing.swap(false, Ordering::SeqCst) {
            conn.execute_batch("ALTER TABLE messages_gone RENAME TO messages;")
                .unwrap();
        }
    });
    let mut db = Db::open(path, &[6u8; 32]).unwrap();
    db.start_queue_writer_with(Some(hook));
    let state = AppState::persistent(Config::default(), kt_log::KtLog::generate(), db);
    let stall = Stall {
        armed,
        reached: Some(reached),
        release,
    };
    (state, stall)
}

impl Stall {
    async fn reached(&mut self) {
        let rx = self.reached.take().unwrap();
        tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(10)))
            .await
            .unwrap()
            .expect("the writer reached its commit");
    }
}

fn message(to: &str, id: &str) -> Envelope {
    Envelope {
        to: IdentityHash::from_identifier(to),
        ciphertext: format!("ciphertext-of-{id}"),
        kind: PayloadKind::Message,
        msg_id: id.into(),
        expires_at: None,
        wake: WakeClass::None,
        raw_identifier: None,
    }
}

/// A socket of `to`'s, registered as the delivery socket registers one.
fn socket(state: &AppState, to: &str) -> tokio::sync::mpsc::UnboundedReceiver<String> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let hash = IdentityHash::from_identifier(to);
    super::ws::subscribe(&mut state.lock_inner(), hash.as_str(), &tx);
    rx
}

/// The message ids a socket was handed so far (and whether it heard `Ready`): the first frame
/// waited for generously (a slow runner), then until it stays quiet.
async fn handed(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> (Vec<String>, bool) {
    let (mut ids, mut ready) = (Vec::new(), false);
    let mut wait = Duration::from_secs(10);
    while let Ok(Some(frame)) = tokio::time::timeout(wait, rx.recv()).await {
        wait = Duration::from_millis(300);
        let v: serde_json::Value = serde_json::from_str(&frame).unwrap();
        match v["type"].as_str() {
            Some("message") => ids.push(v["envelope"]["msg_id"].as_str().unwrap().to_owned()),
            Some("ready") => ready = true,
            _ => {}
        }
    }
    (ids, ready)
}

/// What a restart would load, closing `state` (and so its writer) first.
fn reload(state: AppState, path: &str) -> Vec<String> {
    drop(state);
    let db = Db::open(path, &[6u8; 32]).unwrap();
    db.load_messages(1)
        .unwrap()
        .into_iter()
        .map(|e| e.msg_id)
        .collect()
}

fn remove(path: &str) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
}

/// A message whose insert fails (a full disk) is answered "not stored" — and reaches no
/// socket: not the one connected when it was posted (its live push), not one that connected
/// while its commit was running (its backlog), and it is not held for later ones either.
/// Its sender sends it again; that copy is stored and handed to each socket once. Through
/// the first 0.1.72 candidate it was pushed live all the same and stayed held, so the
/// recipient got it although its sender showed it failed.
#[tokio::test]
async fn a_message_that_was_not_stored_reaches_no_socket_and_is_not_held() {
    let path = temp_path();
    let (state, mut stall) = stalled_state(&path, true, true);
    let env = message("failing-recipient", "m-1");
    let mut early = socket(&state, "failing-recipient");
    let send = tokio::spawn(app(state.clone()).oneshot(post(&env, "10.0.1.1")));
    stall.reached().await;
    let mut late = socket(&state, "failing-recipient");
    stall.release.send(()).unwrap();
    let sent = tokio::time::timeout(Duration::from_secs(10), send).await;
    let sent = sent.unwrap().unwrap().unwrap();
    assert_eq!(sent.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(handed(&mut early).await, (vec![], true), "pushed live");
    assert_eq!(handed(&mut late).await, (vec![], true), "in a backlog");
    assert_eq!(state.lock_inner().store.depth(&env.to), 0, "still held");

    // Sent again: stored afresh, handed to each socket once, held, on disk.
    let again = app(state.clone()).oneshot(post(&env, "10.0.1.2")).await;
    assert_eq!(again.unwrap().status(), StatusCode::ACCEPTED);
    assert_eq!(handed(&mut early).await.0, ["m-1"]);
    assert_eq!(handed(&mut late).await.0, ["m-1"]);
    assert_eq!(state.lock_inner().store.depth(&env.to), 1);
    let mut fresh = socket(&state, "failing-recipient");
    assert_eq!(handed(&mut fresh).await, (vec!["m-1".to_owned()], true));
    assert_eq!(reload(state, &path), ["m-1"], "on disk once");
    remove(&path);
}

/// The sender's retry arrives while the first write is still running, and that write then
/// fails: the retry's write (of the held copy) is the one that stores it, and hands it to
/// each socket once — the one connected all along and the one whose backlog ran while it
/// was not stored yet. Nothing is dropped from memory that the disk has.
#[tokio::test]
async fn a_retry_that_stores_what_the_first_write_lost_hands_it_over_once() {
    let path = temp_path();
    let (state, mut stall) = stalled_state(&path, true, true);
    let env = message("retry-recipient", "m-1");
    let mut early = socket(&state, "retry-recipient");
    let send = tokio::spawn(app(state.clone()).oneshot(post(&env, "10.0.2.1")));
    stall.reached().await;
    let mut late = socket(&state, "retry-recipient");
    let holders = |state: &AppState| {
        let inner = state.lock_inner();
        Arc::strong_count(inner.store.held(&env.to, "m-1").unwrap().1)
    };
    let before = holders(&state);
    let retry = tokio::spawn(app(state.clone()).oneshot(post(&env, "10.0.2.2")));
    // Until the retry has submitted its write (under the lock, where it also took two
    // handles on the copy's durability: its own and its delivery's).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while holders(&state) < before + 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the retry never wrote"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    stall.release.send(()).unwrap();
    let retried = tokio::time::timeout(Duration::from_secs(10), retry).await;
    assert_eq!(
        retried.unwrap().unwrap().unwrap().status(),
        StatusCode::ACCEPTED
    );
    // The first post is answered before or after the retry's commit: either is honest.
    let sent = tokio::time::timeout(Duration::from_secs(10), send).await;
    let sent = sent.unwrap().unwrap().unwrap().status();
    assert!(
        sent == StatusCode::ACCEPTED || sent == StatusCode::SERVICE_UNAVAILABLE,
        "{sent}"
    );
    assert_eq!(handed(&mut early).await, (vec!["m-1".to_owned()], true));
    assert_eq!(handed(&mut late).await, (vec!["m-1".to_owned()], true));
    assert_eq!(state.lock_inner().store.depth(&env.to), 1, "held");
    assert_eq!(reload(state, &path), ["m-1"], "on disk once");
    remove(&path);
}

/// A late copy of a message its recipient already took is answered behind the writer, as a
/// copy of a held message and a new message are — not at once, which told anyone who knows a
/// mailbox and a message id (a group's members do) whether its owner took that message in
/// the last hour. So is a message that arrives already expired. Neither is stored.
#[tokio::test]
async fn a_late_copy_of_a_taken_message_is_answered_behind_the_writer_too() {
    let path = temp_path();
    let (state, mut stall) = stalled_state(&path, false, false);
    let bob = IdentityHash::from_identifier("taken-bob");
    for id in ["held-1", "taken-1"] {
        let r = app(state.clone())
            .oneshot(post(&message("taken-bob", id), "10.0.3.1"))
            .await;
        assert_eq!(r.unwrap().status(), StatusCode::ACCEPTED);
    }
    super::ws::take(&mut state.lock_inner(), &bob, "taken-1".into());

    // The writer is busy: a message to someone else waits in its commit.
    stall.armed.store(true, Ordering::SeqCst);
    let busy =
        tokio::spawn(app(state.clone()).oneshot(post(&message("taken-carol", "x"), "10.0.3.2")));
    stall.reached().await;
    let expired = Envelope {
        expires_at: Some(1),
        ..message("taken-bob", "expired-1")
    };
    let probes = [
        message("taken-bob", "taken-1"),
        message("taken-bob", "held-1"),
        message("taken-bob", "fresh-1"),
        expired,
    ];
    let mut waiting = Vec::new();
    for (i, probe) in probes.iter().enumerate() {
        let ip = format!("10.0.3.{}", 10 + i);
        waiting.push(tokio::spawn(app(state.clone()).oneshot(post(probe, &ip))));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    for (probe, answer) in probes.iter().zip(&waiting) {
        assert!(
            !answer.is_finished(),
            "{} answered while the writer was busy",
            probe.msg_id
        );
    }
    stall.release.send(()).unwrap();
    for answer in waiting.into_iter().chain([busy]) {
        let answer = tokio::time::timeout(Duration::from_secs(10), answer).await;
        assert_eq!(
            answer.unwrap().unwrap().unwrap().status(),
            StatusCode::ACCEPTED
        );
    }
    let held: Vec<_> = state
        .lock_inner()
        .store
        .fetch(&bob, crate::state::now())
        .into_iter()
        .map(|e| e.msg_id)
        .collect();
    assert_eq!(held, ["held-1", "fresh-1"], "nothing taken or expired held");
    let mut on_disk = reload(state, &path);
    on_disk.sort();
    assert_eq!(
        on_disk,
        ["fresh-1", "held-1", "x"],
        "nothing taken or expired stored"
    );
    remove(&path);
}
