//! An unlock with the network gone: usable at once, and its relay steps done when the
//! network comes back — not skipped, not racing a lock (see `unlock_steps`).

use std::time::Duration;

use tokio::time::Instant;

use crate::call::test_relay::{room_recorder, Asked, Net};
use crate::cmd::setup::UNLOCK_STEP;
use crate::*;

/// A locked device of `name`'s account against a stand-in relay that answers an unlock's
/// steps; returns the session, the account to unlock with, and the relay.
pub(super) fn locked(name: &str) -> (Arc<Mutex<Session>>, Account, Asked) {
    let (client, asked) = room_recorder();
    asked.answer_unlocks();
    let s = Session {
        client: Some(client),
        data_dir: std::env::temp_dir().join(format!(
            "sona-unlock-{}-{}",
            std::process::id(),
            client_core::callstate::random_call_id()
        )),
        ..Session::default()
    };
    std::fs::create_dir_all(&s.data_dir).unwrap();
    let account = crate::call::group_test_mesh::account(name);
    (Arc::new(Mutex::new(s)), account, asked)
}

/// The unlock the commands run (`unlock`, the PIN, the biometric, the silent one), bounded
/// well below one relay step: it must not wait on the relay at all.
async fn unlock(inner: &Arc<Mutex<Session>>, account: Account) {
    let mut s = inner.lock().await;
    tokio::time::timeout(
        Duration::from_millis(500),
        finish_unlock(inner, &mut s, account),
    )
    .await
    .expect("the unlock waited on the relay")
    .expect("the unlock failed");
}

pub(super) async fn until(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn an_unlock_with_the_network_gone_is_usable_at_once_and_finishes_its_steps_later() {
    // The unlock clears the device's locked-state generics: device state every test shares.
    let _device = crate::test_device::take().await;
    let (inner, account, asked) = locked("bob");
    let key = account.ratchet_ref().identity_key();
    // The relay answered at an earlier unlock.
    inner.lock().await.prefs.relay_multi_device = Some(true);
    asked.set_net(Net::BlackHole);
    unlock(&inner, account).await;
    {
        let s = inner.lock().await;
        assert!(s.account.is_some());
        assert!(s.multi_device, "the capability the relay last answered");
        assert_eq!(
            s.history.self_primary_key(),
            Some(key.as_str()),
            "seeded at the unlock, for kick detection"
        );
    }
    // Every command gets in at once, all through the time the steps take to give up.
    let end = Instant::now() + UNLOCK_STEP * 4;
    while Instant::now() < end {
        let s = tokio::time::timeout(Duration::from_millis(300), inner.lock())
            .await
            .expect("something holds the session after the unlock");
        drop(s);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        asked.key_uploads.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    let vault = inner.lock().await.vault_path();
    let sealed = std::fs::read(&vault).unwrap();
    // The network comes back: the steps finish without another unlock.
    asked.set_net(Net::Up);
    until("the capabilities asked again", 10, || {
        asked.capabilities.load(std::sync::atomic::Ordering::SeqCst) > 0
    })
    .await;
    until("the one-time keys uploaded", 10, || {
        asked.key_uploads.load(std::sync::atomic::Ordering::SeqCst) > 0
    })
    .await;
    assert_ne!(
        std::fs::read(&vault).unwrap(),
        sealed,
        "the minted keys were sealed into the vault before their upload"
    );
}

/// With no answer kept (the first unlock after an update), the unlock asks — bounded — and
/// keeps the answer; with the network down it does not wait, and the steps learn it when the
/// network is back.
#[tokio::test]
async fn the_capability_is_asked_when_none_was_kept() {
    let _device = crate::test_device::take().await;
    let (inner, account, _asked) = locked("bob");
    unlock(&inner, account).await;
    {
        let s = inner.lock().await;
        assert!(s.multi_device);
        assert_eq!(
            s.prefs.relay_multi_device,
            Some(true),
            "kept for the next unlock"
        );
    }

    let (inner, account, asked) = locked("carol");
    asked.set_net(Net::Down);
    unlock(&inner, account).await;
    {
        let s = inner.lock().await;
        assert!(!s.multi_device && s.prefs.relay_multi_device.is_none());
    }
    asked.set_net(Net::Up);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !inner.lock().await.multi_device {
        assert!(Instant::now() < deadline, "the capability was never learnt");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(inner.lock().await.prefs.relay_multi_device, Some(true));
}

/// A lock ends the unlock's steps: none starts after it, and nothing of them reaches the
/// session.
#[tokio::test]
async fn a_lock_ends_the_steps_of_the_unlock_before_it() {
    let _device = crate::test_device::take().await;
    let (inner, account, asked) = locked("bob");
    // As an earlier unlock found it; the relay now says otherwise.
    inner.lock().await.prefs.relay_multi_device = Some(false);
    asked.set_net(Net::BlackHole);
    unlock(&inner, account).await;
    do_lock(&inner).await;
    asked.set_net(Net::Up);
    tokio::time::sleep(UNLOCK_STEP * 3).await;
    // At most the probe that was already on its way at the lock (on a slow machine its
    // connection can open after the network is back) — and its answer is not written.
    assert!(asked.capabilities.load(std::sync::atomic::Ordering::SeqCst) <= 1);
    assert_eq!(
        asked.key_uploads.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    let s = inner.lock().await;
    assert!(s.account.is_none());
    assert!(!s.multi_device && s.prefs.relay_multi_device == Some(false));
}

/// The push registration an unlock starts (Android, connection + push) signs under the
/// session lock and does its relay round trips without it: with the network gone it holds
/// nothing, and it registers once the network is back.
#[tokio::test]
async fn a_push_registration_with_the_network_gone_holds_nothing() {
    let _device = crate::test_device::take().await;
    let (inner, account, asked) = locked("bob");
    {
        let mut s = inner.lock().await;
        s.account = Some(account);
        s.prefs.delivery_mode = "cp".into();
    }
    let endpoint = "https://push.invalid/sona-test".to_string();
    eng().set_up_endpoint(Some(endpoint.clone()));
    // Engine state every test shares: put back however this test ends.
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            eng().set_up_endpoint(None);
        }
    }
    let _reset = Reset;
    asked.set_net(Net::BlackHole);
    let run = {
        let inner = inner.clone();
        tokio::spawn(async move { do_push_registration(&inner).await })
    };
    for _ in 0..10 {
        let s = tokio::time::timeout(Duration::from_millis(300), inner.lock())
            .await
            .expect("the push registration holds the session");
        drop(s);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the registration never gave up")
        .unwrap();
    assert!(inner.lock().await.prefs.push_endpoint.is_none());
    asked.set_net(Net::Up);
    do_push_registration(&inner).await;
    assert_eq!(
        inner.lock().await.prefs.push_endpoint.as_deref(),
        Some(endpoint.as_str())
    );
    assert_eq!(
        asked.push_posts.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}
