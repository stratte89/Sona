//! The request timing log (`REQ_LOG=1`) observes and never changes an answer.
//!
//! Its own test binary: the switch is read once per process, so it is set here before
//! anything else runs and every request below goes through the timed path — the
//! middleware, the timed state lock and the timed database connection.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use protocol_types::{Envelope, IdentityHash, PayloadKind, WakeClass};
use rand::RngCore;
use server::{app, AppState, Config, Db};
use tower::ServiceExt;

fn temp_db_path() -> String {
    let mut n = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut n);
    let hex: String = n.iter().map(|b| format!("{b:02x}")).collect();
    std::env::temp_dir()
        .join(format!("sc-reqlog-{hex}.sqlite"))
        .to_string_lossy()
        .into_owned()
}

#[tokio::test]
async fn with_the_log_on_requests_are_served_as_before() {
    std::env::set_var("REQ_LOG", "1");
    assert!(server::reqlog::enabled());
    server::reqlog::spawn_watchdog();

    let db_path = temp_db_path();
    let state = AppState::persistent(
        Config::default(),
        kt_log::KtLog::generate(),
        Db::open(&db_path, &[7u8; 32]).unwrap(),
    );
    let to = IdentityHash::from_identifier("reqlog-recipient");
    let env = Envelope {
        to: to.clone(),
        ciphertext: "b3BhcXVl".into(),
        kind: PayloadKind::Message,
        msg_id: "m-1".into(),
        expires_at: None,
        wake: WakeClass::None,
        raw_identifier: None,
    };
    let post = |body: String| {
        Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    };
    let body = serde_json::to_string(&env).unwrap();

    let resp = app(state.clone()).oneshot(post(body)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    // Stored in memory and in the database, exactly as with the log off.
    assert_eq!(state.lock_inner().store.depth(&to), 1);
    drop(state);
    let reopened = Db::open(&db_path, &[7u8; 32]).unwrap();
    assert_eq!(
        reopened.load_messages(server::state::now()).unwrap().len(),
        1
    );

    // A path that matches no route is answered as before (its text is never logged).
    let state = AppState::new(Config::default());
    let resp = app(state.clone())
        .oneshot(
            Request::builder()
                .uri("/v1/no-such/route")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    // A malformed body is refused by the extractor before the handler runs.
    let resp = app(state).oneshot(post("{".into())).await.unwrap();
    assert!(resp.status().is_client_error());

    let _ = std::fs::remove_file(&db_path);
}
