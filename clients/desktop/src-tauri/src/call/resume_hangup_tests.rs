//! An end that hangs up while its own network is gone, during a dropped call's resume.
//!
//! The rig found it on the 0.1.69 candidate: maya called theo, theo answered, theo's network
//! went. At +12 s theo hung up; at +25 s his network came back. theo's terminal never reached
//! maya — and a resume offer of his, still in flight when he hung up, did: maya joined its
//! room and showed "reconnecting…" until her window closed, about 100 s after theo was
//! reachable again.
//!
//! Real handlers on both ends, real sealing, each device's network played by its stand-in
//! relay (`test_relay`): a black hole while theo is offline — connections accepted and never
//! answered, as over a path that died — and up again after.

use std::time::Duration;

use super::group_test_mesh::{real_pair, Device};
use super::test_relay::Net;
use crate::*;
use client_core::callstate::random_call_id;

/// The call both ends were in.
struct Dropped {
    instance: String,
    offer: String,
    room: String,
}

impl Dropped {
    fn new() -> Self {
        Dropped {
            instance: random_call_id(),
            offer: random_call_id(),
            room: random_call_id(),
        }
    }

    /// `at`'s side of it, connected half a minute ago and dropped now: waiting for its resume.
    async fn hold(&self, at: &Device, peer: &Device, peer_name: &str, caller: bool) {
        let mut call = crate::call::system::tests::a_call(&random_call_id(), &self.room);
        call.call_instance_id = self.instance.clone();
        call.offer_id = self.offer.clone();
        call.peer_username = peer_name.into();
        call.peer_key = peer.key.clone();
        call.peer_device_key = peer.key.clone();
        call.peer_reply_to_mailbox = at
            .client
            .device_mailbox(peer_name, client_core::PRIMARY_DEVICE_ID)
            .unwrap();
        call.caller = caller;
        call.clock = CallClock::connected_for(30);
        let mut s = at.inner.lock().await;
        // Each end recorded the call as it rang (the caller as it placed it).
        let now = now_secs();
        let _ = s.calls().registry.receive_offer(
            &self.instance,
            &self.offer,
            now - 35,
            now + 10,
            now,
            3600,
        );
        s.reconnect = Some(PendingReconnect::of(&call));
    }
}

/// What the outbox's scheduler does for the app's one session: send what `at` has queued.
/// (Spawned: on the old outbox a post into the black hole never came back.)
fn send_queued(at: &Device) {
    let (inner, client) = (at.inner.clone(), at.client.clone());
    tokio::spawn(async move { crate::outbox::drain_call_outbox(&inner, &client).await });
}

/// The call-history entries `at` has for `peer`.
async fn call_entries(at: &Device, peer: &Device) -> usize {
    let s = at.inner.lock().await;
    s.history
        .messages(&peer.key)
        .iter()
        .filter(|m| m.system && m.body.starts_with("📞"))
        .count()
}

/// What reached `from`'s relay that `to` opens, oldest first: the events, as `to` reads them.
async fn arrived_for(from: &Device, to: &Device) -> Vec<(client_core::Envelope, InboundEvent)> {
    let posted: Vec<serde_json::Value> = from.asked.posted.lock().unwrap().clone();
    let mut seen = Vec::new();
    for value in posted {
        let Ok(envelope) = serde_json::from_value::<client_core::Envelope>(value) else {
            continue;
        };
        if let Some(event) = to.open(&envelope).await {
            seen.push((envelope, event));
        }
    }
    seen
}

fn is_terminal(event: &InboundEvent) -> bool {
    matches!(event, InboundEvent::CallTerminalV2 { .. })
}

fn is_resume_offer(event: &InboundEvent) -> bool {
    matches!(event, InboundEvent::CallOfferedV2 { resume_of, .. } if !resume_of.is_empty())
}

/// Until `from`'s relay has had a terminal for `to` (bounded): when it arrived.
async fn terminal_arrives(from: &Device, to: &Device, within: Duration) -> Option<InboundEvent> {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        // Opening consumes the ratchet's message keys, so each copy is looked at once.
        let fresh: Vec<serde_json::Value> = std::mem::take(&mut *from.asked.posted.lock().unwrap());
        for value in fresh {
            let Ok(envelope) = serde_json::from_value::<client_core::Envelope>(value) else {
                continue;
            };
            if let Some(event) = to.open(&envelope).await {
                if is_terminal(&event) {
                    return Some(event);
                }
                assert!(
                    !is_resume_offer(&event),
                    "a resume offer was posted after the hang-up"
                );
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

/// The rig's case, on its clock from theo's drop (noticed 8 s after his network went): he
/// hangs up 4 s later, and his network is back 13 s after that.
#[tokio::test]
async fn an_end_that_hangs_up_offline_is_heard_once_its_network_is_back() {
    let pair = real_pair();
    // theo owns the pair (the smaller key): he is the end that re-offers.
    let (theo, maya, maya_name, theo_name) =
        (&pair.owner, &pair.peer, pair.peer_name, pair.owner_name);
    let call = Dropped::new();
    call.hold(theo, maya, maya_name, false).await;
    call.hold(maya, theo, theo_name, true).await;

    theo.asked.set_net(Net::BlackHole);
    let reoffer = tokio::spawn(super::resume_offer::reoffer(
        theo.inner.clone(),
        theo.client.clone(),
        call.room.clone(),
    ));
    // The grace is over and the first offer is out, into the black hole.
    tokio::time::sleep(Duration::from_secs(4)).await;
    call_hangup_inner(&theo.inner).await.unwrap();
    send_queued(theo);
    // The hang-up stops the resume at once: the offer in flight is not waited out.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        reoffer.is_finished(),
        "the resume outlived the hang-up by a second"
    );

    tokio::time::sleep(Duration::from_secs(12)).await;
    theo.asked.set_net(Net::Up);
    let back = tokio::time::Instant::now();
    let terminal = terminal_arrives(theo, maya, Duration::from_secs(10))
        .await
        .expect("theo's hang-up never reached the relay after his network came back");
    let after = back.elapsed();
    eprintln!("theo's terminal reached the relay {after:?} after his network came back");
    assert!(
        after < Duration::from_secs(5),
        "the terminal got out {after:?} after the network came back"
    );

    // maya hears it, and the call is over there: no room joined, one entry in her history.
    handle_call_signal(&maya.inner, &maya.client, terminal).await;
    {
        let s = maya.inner.lock().await;
        assert!(s.reconnect.is_none() && s.resuming.is_none() && s.call.is_none());
    }
    assert!(maya.asked.rooms.lock().unwrap().is_empty());
    assert_eq!(call_entries(maya, theo).await, 1);
    // And nothing else comes out of theo: no offer, no second ending.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(arrived_for(theo, maya).await.is_empty());
}

/// theo's resume offer, sealed as his re-offer loop seals it.
async fn resume_offer(
    theo: &Device,
    maya_name: &str,
    maya: &Device,
    call: &Dropped,
) -> client_core::Envelope {
    let mut s = theo.inner.lock().await;
    let device = s.history.self_device_id();
    let account = s.account.as_mut().unwrap();
    let ticket = client_core::call::CallTicket::mint();
    let created_at = now_secs();
    theo.client
        .prepare_call_offer_v2(
            account,
            &contact_for(maya_name, &maya.key),
            &call.instance,
            &random_call_id(),
            &ticket.call_id,
            &ticket.key_b64,
            created_at,
            created_at + client_core::callstate::CALL_RING_TIMEOUT_SECS,
            created_at + client_core::callstate::CALL_SIGNAL_TTL_SECS,
            &device,
            &call.room,
        )
        .unwrap()
}

/// theo's hang-up, as maya will read it, and the resume offer he had in flight.
async fn hung_up_with_an_offer_out() -> (
    super::group_test_mesh::Pair,
    Dropped,
    InboundEvent,
    InboundEvent,
) {
    let pair = real_pair();
    let call = Dropped::new();
    {
        let (theo, maya) = (&pair.owner, &pair.peer);
        call.hold(theo, maya, pair.peer_name, false).await;
        call.hold(maya, theo, pair.owner_name, true).await;
    }
    let offer = resume_offer(&pair.owner, pair.peer_name, &pair.peer, &call).await;
    call_hangup_inner(&pair.owner.inner).await.unwrap();
    send_queued(&pair.owner);
    let terminal = terminal_arrives(&pair.owner, &pair.peer, Duration::from_secs(5))
        .await
        .expect("the hang-up's terminal");
    let offer = pair.peer.open(&offer).await.expect("maya opens the offer");
    assert!(is_resume_offer(&offer));
    (pair, call, terminal, offer)
}

/// The offer theo had in flight lands after his terminal: maya has ended the call, and the
/// offer neither rings nor joins nor brings "reconnecting…" back.
#[tokio::test]
async fn a_resume_offer_landing_after_the_hang_up_is_nothing() {
    let (pair, _call, terminal, offer) = hung_up_with_an_offer_out().await;
    let (theo, maya) = (&pair.owner, &pair.peer);
    handle_call_signal(&maya.inner, &maya.client, terminal).await;
    handle_call_signal(&maya.inner, &maya.client, offer).await;
    {
        let s = maya.inner.lock().await;
        assert!(s.reconnect.is_none() && s.resuming.is_none() && s.call.is_none());
        assert!(s.incoming.is_none(), "a resume offer never rings");
    }
    assert!(maya.asked.rooms.lock().unwrap().is_empty());
    assert_eq!(call_entries(maya, theo).await, 1);
}

/// The other order: the offer lands first and maya goes to its room (here the room cannot be
/// joined, and the call goes back to waiting, as inside the window it does); theo's terminal
/// then ends it — though it names the offer of the call, not the one maya took.
#[tokio::test]
async fn a_hang_up_landing_after_its_resume_offer_still_ends_the_call() {
    let (pair, _call, terminal, offer) = hung_up_with_an_offer_out().await;
    let (theo, maya) = (&pair.owner, &pair.peer);
    handle_call_signal(&maya.inner, &maya.client, offer).await;
    assert_eq!(
        maya.asked.rooms.lock().unwrap().len(),
        1,
        "maya tried the room"
    );
    handle_call_signal(&maya.inner, &maya.client, terminal).await;
    {
        let s = maya.inner.lock().await;
        assert!(s.reconnect.is_none() && s.resuming.is_none() && s.call.is_none());
    }
    assert_eq!(call_entries(maya, theo).await, 1);
}

/// One terminal lives a minute, the peer's window two: an end that has not got out is
/// sealed afresh while the last has not reached the relay — and never again once it has.
#[tokio::test]
async fn an_end_not_yet_out_is_told_afresh_until_it_is() {
    let pair = real_pair();
    let (theo, maya) = (&pair.owner, &pair.peer);
    let call = Dropped::new();
    call.hold(theo, maya, pair.peer_name, false).await;
    theo.asked.set_net(Net::BlackHole);
    let reason = client_core::callstate::CallTerminalReason::DeclinedHere;
    let first = {
        let mut s = theo.inner.lock().await;
        let rc = s.reconnect.take().unwrap();
        let ended = EndedCall::of_reconnect(&rc);
        let sent = tell_peer(&theo.client, &mut s, &ended, reason);
        assert_eq!(sent.len(), 1, "one terminal, to the device that called");
        let every = Duration::from_millis(1500);
        let until = tokio::time::Instant::now() + Duration::from_secs(6);
        keep_telling(
            theo.inner.clone(),
            theo.client.clone(),
            ended,
            reason,
            sent.clone(),
            until,
            every,
        );
        sent
    };
    send_queued(theo);
    tokio::time::sleep(Duration::from_millis(2000)).await;
    let queued = crate::outbox::queued_controls(&*theo.inner.lock().await);
    assert!(queued.is_superset(&first), "the first is still out there");
    assert_eq!(queued.len(), 2, "and a fresh one is queued beside it");

    // The network is back: both get out, and that is the end of it.
    theo.asked.set_net(Net::Up);
    send_queued(theo);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !crate::outbox::queued_controls(&*theo.inner.lock().await).is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the terminals never got out"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(
        crate::outbox::queued_controls(&*theo.inner.lock().await).is_empty(),
        "told again after the relay had it"
    );
    let ends = arrived_for(theo, maya).await;
    assert!(ends.iter().all(|(_, event)| is_terminal(event)));
    assert!(
        !ends.is_empty() && ends.len() <= 2,
        "{} terminals",
        ends.len()
    );
}

/// The vault locks while the call says "reconnecting…": nothing could be sealed after the
/// lock, so the end is sealed before it — and posted without the vault, whose outbox the
/// lock drops. The peer's resume ends there instead of waiting out its window.
#[tokio::test]
async fn locking_while_reconnecting_ends_the_call_at_the_peer() {
    let pair = real_pair();
    let (theo, maya) = (&pair.owner, &pair.peer);
    let call = Dropped::new();
    call.hold(theo, maya, pair.peer_name, false).await;
    call.hold(maya, theo, pair.owner_name, true).await;

    crate::do_lock(&theo.inner).await;
    assert!(theo.inner.lock().await.account.is_none(), "locked");
    let terminal = terminal_arrives(theo, maya, Duration::from_secs(5))
        .await
        .expect("the lock told maya nothing");
    handle_call_signal(&maya.inner, &maya.client, terminal).await;
    let s = maya.inner.lock().await;
    assert!(s.reconnect.is_none() && s.resuming.is_none() && s.call.is_none());
}

/// The same with theo's network gone when he locks — often why the call dropped: the end
/// sealed before the lock gets out once the network is back, inside its lifetime.
#[tokio::test]
async fn locking_while_reconnecting_offline_tells_the_peer_once_back() {
    let pair = real_pair();
    let (theo, maya) = (&pair.owner, &pair.peer);
    let call = Dropped::new();
    call.hold(theo, maya, pair.peer_name, false).await;
    theo.asked.set_net(Net::BlackHole);
    crate::do_lock(&theo.inner).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    theo.asked.set_net(Net::Up);
    let back = tokio::time::Instant::now();
    terminal_arrives(theo, maya, Duration::from_secs(10))
        .await
        .expect("the end sealed before the lock never got out");
    assert!(
        back.elapsed() < Duration::from_secs(5),
        "out {:?} after the network came back",
        back.elapsed()
    );
}

/// A lock posts what it hands over exactly once — also with a drain already pursuing it —
/// and leaves none of it in the vault: the next unlock's drain posts nothing again. (A
/// second copy reaching a receiver that already opened the first reads there as "a
/// message that could not be decrypted".)
#[tokio::test]
async fn a_lock_posts_each_end_once_and_the_unlock_posts_nothing_again() {
    let pair = real_pair();
    let (theo, maya) = (&pair.owner, &pair.peer);
    let call = Dropped::new();
    call.hold(theo, maya, pair.peer_name, false).await;
    let data_key = theo.inner.lock().await.account.as_ref().unwrap().data_key();
    // Something already queued and being pursued when the lock comes.
    {
        let mut s = theo.inner.lock().await;
        let rc = s.reconnect.as_ref().unwrap();
        let ended = EndedCall::of_reconnect(rc);
        tell_peer(
            &theo.client,
            &mut s,
            &ended,
            client_core::callstate::CallTerminalReason::DeclinedHere,
        );
    }
    send_queued(theo);
    crate::do_lock(&theo.inner).await;
    tokio::time::sleep(Duration::from_secs(4)).await;

    // "Unlock": the vault's history back, and its drain.
    let history_path = theo.inner.lock().await.history_path();
    let reopened = History::open(&data_key, &std::fs::read(history_path).unwrap());
    assert!(
        reopened.call_outbox_due(now_secs() + 3600).is_empty(),
        "the vault still holds controls the lock handed over"
    );
    theo.inner.lock().await.history = reopened;
    send_queued(theo);
    tokio::time::sleep(Duration::from_secs(4)).await;

    let posted: Vec<serde_json::Value> = theo.asked.posted.lock().unwrap().clone();
    let mut per_id = std::collections::HashMap::<String, usize>::new();
    for value in &posted {
        let id = value["msg_id"].as_str().unwrap_or_default().to_string();
        *per_id.entry(id).or_default() += 1;
    }
    assert!(!per_id.is_empty(), "nothing was posted");
    for (id, n) in &per_id {
        assert_eq!(*n, 1, "{id} posted {n} times");
    }
    // And maya hears the end.
    assert!(terminal_arrives(theo, maya, Duration::from_secs(1))
        .await
        .is_some());
}
