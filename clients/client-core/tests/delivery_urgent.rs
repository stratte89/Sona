//! The delivery socket while a dropped call is being resumed.
//!
//! The resume offer arrives on it, and after a network that dropped everything it may be a
//! zombie: TCP says nothing, and the ordinary watchdog waits 75 s. Made urgent
//! (`Subscription::set_urgent`), a dead socket is given up within seconds — and a live one,
//! which answers its pings, is not.

use std::time::{Duration, Instant};

use client_core::Client;
use crypto_core::create_account_with_username;

mod common;
#[path = "liveness/harness.rs"]
mod harness;
use harness::*;

/// A subscription for a fresh account, its socket through `path`.
async fn subscribed(path: &std::sync::Arc<Path>, name: &str) -> client_core::Subscription {
    let relay = Relay::start().await;
    let direct = Client::new(&relay.base, &relay.ws, &relay.pinned);
    let (mut account, _) = create_account_with_username(name, "Liveness-Password-123!").unwrap();
    direct.register(&mut account, 2).await.unwrap();
    let tcp: std::net::SocketAddr = relay.base.trim_start_matches("http://").parse().unwrap();
    let front = tcp_path(tcp, path.clone()).await;
    let via = Client::new(&relay.base, format!("ws://{front}/v1/ws"), &relay.pinned);
    let hash = account.identity_hash().as_str().to_string();
    let challenge = via.socket_challenge(&hash).await.unwrap();
    let signature = account.ratchet_ref().sign(&challenge.signing_message());
    let mut sub = via.subscribe_signed(challenge, signature).await.unwrap();
    // The relay's `ready` (and anything queued) first.
    while let Ok(Ok(Some(_))) =
        tokio::time::timeout(Duration::from_millis(500), sub.next_frame()).await
    {}
    // (The relay's tasks hold their own state: it lives on as long as the runtime does.)
    drop(relay);
    sub
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_urgent_socket_on_a_dead_network_is_given_up_within_seconds() {
    let path = Path::new();
    let mut sub = subscribed(&path, "urgentdead").await;
    sub.set_urgent(true);
    let at = Instant::now();
    path.set(BLACKHOLE);
    let ended = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match sub.next_frame().await {
                Ok(Some(_)) => {}
                other => return other.map(|_| ()),
            }
        }
    })
    .await;
    let took = at.elapsed();
    eprintln!("dead delivery socket, urgent: given up after {took:.1?} ({ended:?})");
    assert!(
        matches!(ended, Ok(Err(_))) && took <= Duration::from_secs(10),
        "an urgent socket on a dead network was kept {took:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_urgent_socket_that_answers_is_kept() {
    let path = Path::new();
    let mut sub = subscribed(&path, "urgentlive").await;
    sub.set_urgent(true);
    let kept = tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            match sub.next_frame().await {
                Ok(Some(_)) => {}
                other => return other.map(|_| ()),
            }
        }
    })
    .await;
    assert!(kept.is_err(), "a live urgent socket was given up: {kept:?}");
}

/// An urgent socket that was not read for a while — the delivery loop handles a resume
/// offer in between reads, and joining the room can take tens of seconds — is not given up
/// the moment it is read again: time nobody was listening is not silence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_urgent_socket_read_late_is_not_given_up_at_once() {
    let path = Path::new();
    let mut sub = subscribed(&path, "urgentlate").await;
    sub.set_urgent(true);
    tokio::time::sleep(Duration::from_secs(12)).await;
    let read = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            match sub.next_frame().await {
                Ok(Some(_)) => {}
                other => return other.map(|_| ()),
            }
        }
    })
    .await;
    assert!(
        read.is_err(),
        "a live socket read late was given up: {read:?}"
    );
}
