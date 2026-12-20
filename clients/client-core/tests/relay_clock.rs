//! Reading the relay's clock from a signed tree head.
//!
//! **One test, in a binary of its own, on purpose.** It is the only test that looks at
//! the process-wide relay clock rather than a thread-scoped stand-in, and that clock
//! follows whichever relay a `Client` was last built for — so it cannot share a process
//! with tests that build clients for other relays on other threads.

use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
use client_core::{relayclock, Client};
use ed25519_dalek::SigningKey;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A stand-in relay that serves nothing but a signed tree head — stamped with a clock
/// that runs `ahead` seconds ahead of this machine's, which is the one thing a test
/// cannot make the real in-process relay do.
async fn relay_with_clock(signing_key: SigningKey, ahead: Arc<AtomicI64>) -> String {
    let app = axum::Router::new().route(
        "/v1/kt/sth",
        axum::routing::get(move || {
            let (key, ahead) = (signing_key.clone(), ahead.clone());
            async move {
                let relay_now = (unix_now() as i64 + ahead.load(Ordering::Relaxed)) as u64;
                axum::Json(kt_log::SignedTreeHead::create(
                    0, &[0u8; 32], relay_now, &key,
                ))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap();
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn a_device_measures_how_far_its_clock_is_from_the_relays() {
    let signing_key = SigningKey::from_bytes(&rand::random());
    let pinned = STANDARD_NO_PAD.encode(signing_key.verifying_key().to_bytes());
    let ahead = Arc::new(AtomicI64::new(40));
    let base = relay_with_clock(signing_key.clone(), ahead.clone()).await;
    let clock = relayclock::global();

    // Nothing read yet: the local clock is used as it stands.
    let client = Client::new(&base, "ws://127.0.0.1:1", &pinned);
    assert!(clock.needs_sync());
    assert_eq!(relayclock::offset_secs(), 0);

    // The relay's clock is 40 s ahead of ours — we are 40 s *behind* it.
    let offset = client.sync_relay_clock().await.unwrap();
    assert!((offset - 40).abs() <= 1, "measured {offset}s");
    assert!(!clock.needs_sync());
    let now = unix_now();
    assert_eq!(relayclock::to_relay(now), relayclock::shift(now, offset));
    assert_eq!(relayclock::to_local(relayclock::to_relay(now)), now);

    // With a good reading in hand, asking again costs nothing and changes nothing.
    assert!(
        client
            .ensure_relay_clock(std::time::Duration::from_secs(2))
            .await
    );
    assert_eq!(relayclock::offset_secs(), offset);

    // A head that does not verify under the pinned log key is not a reading: a client
    // pinned to a different key learns nothing from this relay, and what was already
    // known is kept rather than replaced.
    let stranger = SigningKey::from_bytes(&rand::random());
    let wrong_pin = STANDARD_NO_PAD.encode(stranger.verifying_key().to_bytes());
    let mispinned = Client::new(&base, "ws://127.0.0.1:1", &wrong_pin);
    assert!(mispinned.sync_relay_clock().await.is_err());
    assert_eq!(relayclock::offset_secs(), offset);

    // The relay's clock agreeing with ours is reported as exactly zero — a device that
    // keeps good time puts the same deadlines on the wire it always did.
    ahead.store(0, Ordering::Relaxed);
    assert_eq!(client.sync_relay_clock().await.unwrap(), 0);
    // …and a clock that runs *ahead* of the relay is measured the other way.
    ahead.store(-25, Ordering::Relaxed);
    let fast = client.sync_relay_clock().await.unwrap();
    assert!((fast + 25).abs() <= 1, "measured {fast}s");

    // A reading belongs to the relay it was taken from. Pointing a client at another
    // relay forgets it, so one relay's offset is never applied to another's deadlines.
    let elsewhere = relay_with_clock(signing_key, Arc::new(AtomicI64::new(0))).await;
    let _other = Client::new(&elsewhere, "ws://127.0.0.1:1", &pinned);
    assert_eq!(relayclock::offset_secs(), 0);
    assert!(clock.needs_sync());

    // And a relay that cannot be reached leaves the device on its own clock, quickly.
    let unreachable = Client::new("http://127.0.0.1:1", "ws://127.0.0.1:1", &pinned);
    let started = std::time::Instant::now();
    assert!(
        !unreachable
            .ensure_relay_clock(std::time::Duration::from_secs(2))
            .await
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    assert_eq!(relayclock::offset_secs(), 0);
}
