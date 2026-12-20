//! A relay that refuses for rate: a send waits and goes, in order, once each; typing stays
//! home meanwhile; self-sync copies wait for the message they copy.

use std::sync::atomic::Ordering;
use std::time::Duration;

use super::*;
use crate::call::group_test_mesh::{real_pair, Device};

/// The ids of the envelopes the device's relay accepted, in arrival order.
fn accepted_ids(device: &Device) -> Vec<String> {
    device
        .take_posted()
        .iter()
        .filter_map(|e| e["msg_id"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn a_send_refused_for_rate_waits_and_goes_once_in_order() {
    let pair = real_pair();
    let owner = &pair.owner;
    // The first post is refused (the relay says: one second); the second message is made
    // inside that second, when the relay would take it.
    owner.asked.refuse_posts(1);

    let first = {
        let inner = owner.inner.clone();
        let peer = pair.peer_name.to_string();
        tokio::spawn(async move { cmd::chat::send_inner(&inner, peer, "one".into(), None).await })
    };
    // The second is made while the first is still waiting on the relay.
    while owner.asked.refused.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let second = {
        let inner = owner.inner.clone();
        let peer = pair.peer_name.to_string();
        tokio::spawn(async move { cmd::chat::send_inner(&inner, peer, "two".into(), None).await })
    };
    let one = first
        .await
        .unwrap()
        .expect("a refusal for rate is not a failure");
    let two = second.await.unwrap().expect("nor for the one behind it");

    assert_eq!(owner.asked.refused.load(Ordering::SeqCst), 1);
    // Each went once, and the later one did not overtake the one that waited.
    assert_eq!(
        accepted_ids(owner),
        vec![one.msg_id.clone(), two.msg_id.clone()]
    );
    assert_eq!(one.status, "sent");
    let s = owner.inner.lock().await;
    let peer_key = s
        .history
        .pinned_contact_key(pair.peer_name)
        .unwrap()
        .to_string();
    let mine: Vec<String> = s
        .history
        .messages(&peer_key)
        .iter()
        .filter(|m| m.direction == client_core::Direction::Outgoing)
        .map(|m| m.body.clone())
        .collect();
    assert_eq!(mine, vec!["one", "two"]);
}

#[tokio::test]
async fn typing_stays_home_while_the_relay_is_refusing() {
    let pair = real_pair();
    let owner = &pair.owner;
    let peer_key = {
        let s = owner.inner.lock().await;
        s.history
            .pinned_contact_key(pair.peer_name)
            .unwrap()
            .to_string()
    };
    let typing = || {
        cmd::chat::set_typing_inner(
            &owner.inner,
            pair.peer_name.to_string(),
            peer_key.clone(),
            true,
        )
    };
    typing().await.unwrap();
    assert_eq!(owner.take_posted().len(), 1, "typing goes out normally");

    // A message the relay refuses for rate (the relay says: one second).
    owner.asked.refuse_posts(1);
    let sent = {
        let (inner, peer) = (owner.inner.clone(), pair.peer_name.to_string());
        tokio::spawn(async move { cmd::chat::send_inner(&inner, peer, "hi".into(), None).await })
    };
    // Once the relay has refused it (however slow this machine is to get there)…
    while owner.asked.refused.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    typing().await.unwrap();
    sent.await.unwrap().unwrap();
    let posted = owner.take_posted();
    assert_eq!(posted.len(), 1, "only the message went: {posted:?}");

    // Once the relay admits us again, typing goes again.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    typing().await.unwrap();
    assert_eq!(owner.take_posted().len(), 1);
}

#[tokio::test]
async fn self_sync_copies_of_a_message_that_did_not_get_out_are_withdrawn() {
    let pair = real_pair();
    let owner = &pair.owner;
    // Real sealed envelopes to stand for self-sync copies (only their ids matter here).
    let sealed = {
        let mut s = owner.inner.lock().await;
        let peer_key = s
            .history
            .pinned_contact_key(pair.peer_name)
            .unwrap()
            .to_string();
        let contact = contact_for(pair.peer_name, &peer_key);
        let sess = &mut *s;
        owner
            .client
            .prepare_typing_fanout(
                sess.account.as_mut().unwrap(),
                &sess.history,
                &contact,
                true,
            )
            .unwrap()
            .remove(0)
    };
    let copy = |id: &str| {
        let mut env = sealed.clone();
        env.msg_id = id.into();
        env
    };
    let now = now_secs();
    let max_jitter = client_core::multidevice::SELF_SYNC_MAX_JITTER_SECS;

    // Queued before anything is posted, due with their jitter.
    let (sent, failed) = (vec![copy("sent-copy")], vec![copy("failed-copy")]);
    let (j1, j2) = {
        let mut s = owner.inner.lock().await;
        let j1 = queue_self_sync(&mut s, &sent).unwrap();
        let j2 = queue_self_sync(&mut s, &failed).unwrap();
        assert_eq!(s.history.outbox_due(now + max_jitter + 2).len(), 2);
        (j1, j2)
    };
    assert!(queue_self_sync(&mut *owner.inner.lock().await, &[]).is_none());

    // The message went: its copy stays. The other never got in: its copy is withdrawn, so
    // no other device of ours shows it as sent.
    settle_self_sync(&owner.inner, &owner.client, &sent, true, j1).await;
    settle_self_sync(&owner.inner, &owner.client, &failed, false, j2).await;
    let s = owner.inner.lock().await;
    let due: Vec<String> = s
        .history
        .outbox_due(now + max_jitter + 2)
        .into_iter()
        .map(|e| e.msg_id)
        .collect();
    assert_eq!(due, vec!["sent-copy"]);
}

/// The durable outbox's posts wait out a refusal in their device's line, as every patient
/// post does: a self-sync copy refused for rate is not overtaken by what is sent to the same
/// device after it (it used to stop at the refusal and try again on the next pass, behind
/// everything sent meanwhile — after enough of that, its device can no longer open it).
#[tokio::test]
async fn the_outbox_waits_out_a_refusal_in_its_line() {
    let pair = real_pair();
    let owner = &pair.owner;
    let sealed = {
        let mut s = owner.inner.lock().await;
        let peer_key = s
            .history
            .pinned_contact_key(pair.peer_name)
            .unwrap()
            .to_string();
        let contact = contact_for(pair.peer_name, &peer_key);
        let sess = &mut *s;
        owner
            .client
            .prepare_typing_fanout(
                sess.account.as_mut().unwrap(),
                &sess.history,
                &contact,
                true,
            )
            .unwrap()
            .remove(0)
    };
    let copy = |id: &str| {
        let mut env = sealed.clone();
        env.msg_id = id.into();
        env
    };
    owner
        .inner
        .lock()
        .await
        .history
        .outbox_push(vec![copy("queued")], now_secs());
    owner.asked.refuse_posts(1);
    let drain = {
        let (inner, client) = (owner.inner.clone(), owner.client.clone());
        tokio::spawn(async move { drain_outbox(&inner, &client).await })
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while owner.asked.refused.load(Ordering::SeqCst) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the drain never posted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Sent to the same device after the queued copy: it goes behind it.
    owner
        .client
        .post_envelope_patient(&copy("later"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), drain)
        .await
        .expect("the drain came back")
        .unwrap();
    assert_eq!(accepted_ids(owner), vec!["queued", "later"]);
    let left = owner.inner.lock().await.history.outbox_due(now_secs() + 60);
    assert!(left.is_empty(), "the posted copy left the outbox");
}
