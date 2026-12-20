//! After an unlock with the network gone — or a connection that accepts and never answers —
//! the commands a page runs by itself (the primary-transfer poll, opening a chat, the read
//! receipt) and a send wait on the relay with the session lock released: everything else
//! answers at once, and the unlock's steps finish when the network is back.

use std::time::Duration;

use tokio::time::Instant;

use super::unlock_steps_tests::{locked, until};
use crate::call::test_relay::{Asked, Net};
use crate::cmd::setup::UNLOCK_STEP;
use crate::*;

/// The session answers every 50 ms for `how_long` (each wait bounded at 300 ms).
async fn answers_throughout(inner: &Arc<Mutex<Session>>, how_long: Duration, what: &str) {
    let end = Instant::now() + how_long;
    while Instant::now() < end {
        let s = tokio::time::timeout(Duration::from_millis(300), inner.lock())
            .await
            .unwrap_or_else(|_| panic!("the session is held: {what}"));
        drop(s);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// An account written to disk as `prepare` leaves it, locked again: what the next unlock
/// opens.
async fn sealed(inner: &Arc<Mutex<Session>>, account: Account, prepare: impl FnOnce(&mut History)) {
    let mut s = inner.lock().await;
    s.account = Some(account);
    prepare(&mut s.history);
    s.persist().unwrap();
}

async fn unlock_within(inner: &Arc<Mutex<Session>>, bound: Duration) {
    let mut s = inner.lock().await;
    let account = s.account.take().unwrap();
    s.history = History::new();
    tokio::time::timeout(bound, finish_unlock(inner, &mut s, account))
        .await
        .expect("the unlock waited on the relay")
        .expect("the unlock failed");
}

fn spawn<T: Send + 'static>(
    f: impl std::future::Future<Output = T> + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    tokio::spawn(f)
}

fn uploads(asked: &Asked) -> usize {
    asked.key_uploads.load(std::sync::atomic::Ordering::SeqCst)
}

/// A primary with a linked device, unlocked while its network is a black hole: the page's
/// primary-transfer poll asked the relay under the session lock, and every command after it
/// (the unlock's own steps too) waited for ever — even after the network came back, as the
/// request was written into a connection that would never answer.
#[tokio::test]
async fn a_linked_primary_unlocked_offline_answers_at_once_and_finishes_later() {
    let _device = crate::test_device::take().await;
    let (inner, account, asked) = locked("maya");
    inner.lock().await.prefs.relay_multi_device = Some(true);
    sealed(&inner, account, |h| h.set_self_roster_seq(0)).await;
    asked.set_net(Net::BlackHole);
    unlock_within(&inner, Duration::from_millis(500)).await;
    assert!(inner.lock().await.multi_device);
    // What the page runs after an unlock, and on opening the chat it was in.
    let poll = spawn({
        let inner = inner.clone();
        async move { crate::cmd::devices::check_transfer(&inner).await }
    });
    let open = spawn({
        let inner = inner.clone();
        async move { crate::cmd::chat::open_chat_inner(&inner, "theo".into()).await }
    });
    answers_throughout(&inner, UNLOCK_STEP * 4, "after an offline unlock").await;
    assert_eq!(uploads(&asked), 0);
    // The network comes back: the steps finish without another unlock, and a poll now
    // gets an answer (the stand-in's proof does not verify: an error, not a wait).
    asked.set_net(Net::Up);
    until("the one-time keys uploaded", 10, || uploads(&asked) > 0).await;
    tokio::time::timeout(
        Duration::from_secs(5),
        crate::cmd::devices::check_transfer(&inner),
    )
    .await
    .expect("the poll waited with the network back")
    .expect_err("the stand-in relay proves nothing");
    poll.abort();
    open.abort();
}

/// The first unlock after an update (no capability kept), single-device, with the network a
/// black hole: the unlock waits for the capability once, bounded; then opening a chat, its
/// read receipt and a send hold nothing, and the badge clears at once.
#[tokio::test]
async fn the_first_unlock_after_an_update_offline_holds_nothing_after_it() {
    let _device = crate::test_device::take().await;
    let (inner, account, asked) = locked("maya");
    let (theo, theo_key) = {
        let mut theo = crate::call::group_test_mesh::account("theo");
        let key = theo.ratchet_ref().identity_key();
        (theo.ratchet().create_bundle(), key)
    };
    let mut account = account;
    account.ratchet().establish_outbound(&theo).unwrap();
    sealed(&inner, account, |h| {
        h.pin_contact("theo", &theo_key, false);
        h.record_full(
            &theo_key,
            Direction::Incoming,
            "m1",
            "are you there?",
            now_secs(),
            None,
            None,
        );
    })
    .await;
    asked.set_net(Net::BlackHole);
    unlock_within(&inner, UNLOCK_STEP + Duration::from_millis(500)).await;
    let open = spawn({
        let inner = inner.clone();
        async move { crate::cmd::chat::open_chat_inner(&inner, "theo".into()).await }
    });
    let seen = spawn({
        let inner = inner.clone();
        let key = theo_key.clone();
        async move { crate::cmd::chat::mark_seen_inner(&inner, "theo".into(), key).await }
    });
    answers_throughout(&inner, Duration::from_millis(600), "opening a chat").await;
    assert!(
        inner
            .lock()
            .await
            .history
            .unseen_incoming_ids(&theo_key)
            .is_empty(),
        "the badge cleared without waiting for the receipt"
    );
    // A send, on the path a multi-device account takes (the rosters asked first).
    inner.lock().await.multi_device = true;
    let send = spawn({
        let inner = inner.clone();
        async move { crate::cmd::chat::send_inner(&inner, "theo".into(), "hi".into(), None).await }
    });
    answers_throughout(&inner, UNLOCK_STEP * 3, "sending").await;
    // The network comes back: the steps the unlock left finish by themselves.
    asked.set_net(Net::Up);
    until("the capability learnt", 10, || {
        asked.capabilities.load(std::sync::atomic::Ordering::SeqCst) > 0
    })
    .await;
    until("the one-time keys uploaded", 10, || uploads(&asked) > 0).await;
    assert_eq!(inner.lock().await.prefs.relay_multi_device, Some(true));
    open.abort();
    send.abort();
    seen.abort();
}

/// A kept "single-device" answer does not outweigh the account's own devices: a primary
/// that published a roster, or a linked device, sends on the multi-device path from the
/// first moment, before the relay is asked again.
#[tokio::test]
async fn the_accounts_own_devices_outweigh_a_kept_single_device_answer() {
    let _device = crate::test_device::take().await;
    for linked in [false, true] {
        let (inner, account, asked) = locked("maya");
        inner.lock().await.prefs.relay_multi_device = Some(false);
        sealed(&inner, account, |h| {
            if linked {
                h.set_self_device("0123456789abcdef0123456789abcdef", false);
            } else {
                h.set_self_roster_seq(0);
            }
        })
        .await;
        asked.set_net(Net::BlackHole);
        unlock_within(&inner, Duration::from_millis(500)).await;
        assert!(inner.lock().await.multi_device, "linked: {linked}");
        do_lock(&inner).await;
    }
}

/// A relay that refuses for rate (`429`, `Retry-After`) is waited out — by a 1:1 send asking
/// for its rosters or posting its message, and by a read receipt — with the session lock
/// released: every other command answers while they wait.
#[tokio::test]
async fn a_refusal_for_rate_is_waited_out_with_the_session_lock_released() {
    use std::sync::atomic::Ordering::SeqCst;
    let pair = crate::call::group_test_mesh::real_pair();
    let (owner, peer) = (&pair.owner, pair.peer_name.to_string());
    let peer_key = {
        let mut s = owner.inner.lock().await;
        let key = s.history.pinned_contact_key(&peer).unwrap().to_string();
        s.history.record_full(
            &key,
            Direction::Incoming,
            "m1",
            "hi",
            now_secs(),
            None,
            None,
        );
        key
    };
    // Waits until `count` reaches `n`, the session answering throughout (bounded: a
    // refusal that never comes fails the test instead of hanging it).
    let refusals_waited = |count: &'static str, n: usize| {
        let asked = owner.asked.clone();
        let inner = owner.inner.clone();
        async move {
            let seen = || match count {
                "kt" => asked.kt_refused.load(SeqCst),
                _ => asked.refused.load(SeqCst),
            };
            let deadline = Instant::now() + Duration::from_secs(30);
            while seen() == 0 {
                assert!(Instant::now() < deadline, "no {count} refusal");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            while seen() < n {
                assert!(
                    Instant::now() < deadline,
                    "{count} refusals: {} of {n}",
                    seen()
                );
                answers_throughout(&inner, Duration::from_millis(200), count).await;
            }
            answers_throughout(&inner, Duration::from_millis(400), count).await;
        }
    };

    // The send's rosters: each refusal waited out with the lock released.
    owner.inner.lock().await.multi_device = true;
    owner.asked.refuse_kt_reads(2);
    let send = spawn({
        let (inner, peer) = (owner.inner.clone(), peer.clone());
        async move { cmd::chat::send_inner(&inner, peer, "one".into(), None).await }
    });
    refusals_waited("kt", 2).await;
    let sent = tokio::time::timeout(Duration::from_secs(10), send)
        .await
        .expect("the send came back")
        .unwrap();
    // The stand-in relay proves nothing: the send fails on its answer, not on the refusals.
    let err = sent.err().expect("the stand-in relay proves nothing");
    assert!(!err.contains("429"), "{err}");

    // The read receipt: its rosters refused, then its post; both waited out unheld, and the
    // receipt goes once (over the session, as when the rosters cannot be had).
    owner.asked.refuse_kt_reads(2);
    owner.asked.refuse_posts(1);
    let seen = spawn({
        let (inner, peer, key) = (owner.inner.clone(), peer.clone(), peer_key.clone());
        async move { cmd::chat::mark_seen_inner(&inner, peer, key).await }
    });
    refusals_waited("kt", 4).await;
    refusals_waited("post", 1).await;
    tokio::time::timeout(Duration::from_secs(10), seen)
        .await
        .expect("the receipt came back")
        .unwrap()
        .expect("a refusal for rate is not a failure");
    assert_eq!(owner.take_posted().len(), 1, "the receipt, once");

    // The send's post (an account on one device: no rosters to ask for).
    owner.inner.lock().await.multi_device = false;
    owner.asked.refuse_posts(2);
    let send = spawn({
        let (inner, peer) = (owner.inner.clone(), peer.clone());
        async move { cmd::chat::send_inner(&inner, peer, "two".into(), None).await }
    });
    refusals_waited("post", 3).await;
    let sent = tokio::time::timeout(Duration::from_secs(10), send)
        .await
        .expect("the send came back")
        .unwrap()
        .expect("a refusal for rate is not a failure");
    let posted = owner.take_posted();
    assert_eq!(posted.len(), 1, "the message, once");
    assert_eq!(posted[0]["msg_id"].as_str(), Some(sent.msg_id.as_str()));
}
