//! A join that ends before this device's offers are out: only the coordinator knows of the
//! answer, and it is told — on a hang-up while joining, and when the join's warm-up does
//! not finish in time. Alice rings Bob and Carol; Bob answers and wins. All three are real
//! accounts, Bob holding sessions to both: what Bob queues is sealed for real and opened by
//! whom it is for.

use std::time::Duration;

use super::group_end::group_call_hangup_inner;
use super::group_signal::handle_group_answer_signal;
use super::group_test_mesh::Group;
use super::group_test_mesh::*;
use super::test_relay::Net;
use crate::*;
use client_core::callstate::{CallTerminalReason, CALL_RING_TIMEOUT_SECS};

struct Trio {
    g: Group,
    alice: Device,
    bob: Device,
    carol: Device,
}

/// Alice rang; Bob is rung by her, and has answered.
async fn bob_answered() -> (Trio, String) {
    let alice = account("alice");
    let (mut bob, carol) = (account("bob"), account("carol"));
    let (mut alice_b, mut carol_b) = (alice, carol);
    for member in [&mut alice_b, &mut carol_b] {
        let bundle = member.ratchet().create_bundle();
        bob.ratchet().establish_outbound(&bundle).unwrap();
    }
    let keys = [&alice_b, &bob, &carol_b].map(|a| a.ratchet_ref().identity_key());
    let g = group_with(
        &alice_b,
        &[("bob", &keys[1]), ("carol", &keys[2])],
        CALL_RING_TIMEOUT_SECS,
    );
    let t = Trio {
        alice: device_with(&g, alice_b, &keys[0]),
        bob: device_with(&g, bob, &keys[1]),
        carol: device_with(&g, carol_b, &keys[2]),
        g,
    };
    t.bob.rung(&t.g, &ticket()).await;
    let nonce = t.bob.answered().await;
    (t, nonce)
}

impl Trio {
    /// What Bob has queued for `member`, opened by it: the terminals among it.
    async fn terminals_for(&self, member: &Device) -> Vec<CallTerminalReason> {
        let mut seen = Vec::new();
        for envelope in self.bob.controls().await {
            if let Some(InboundEvent::GroupCallTerminalV2 {
                reason,
                call_instance_id,
                ..
            }) = member.open(&envelope).await
            {
                assert_eq!(call_instance_id, self.g.ring.call_instance);
                seen.push(reason);
            }
        }
        seen
    }

    /// Alice naming Bob's answer winner, as Bob's delivery loop hands it over.
    fn winner(&self, nonce: &str) -> InboundEvent {
        InboundEvent::GroupCallWinnerV2 {
            sender_identity_key: self.g.alice_key.clone(),
            group_id: self.g.group_id.clone(),
            call_instance_id: self.g.ring.call_instance.clone(),
            ring_id: self.g.ring.ring_id.clone(),
            claim_nonce: nonce.into(),
            winner_device_id: "0".into(),
            expires_at: self.g.ring.deadline.expires_at,
        }
    }
}

/// **A4.** Bob won and is joining; he hangs up before his offers have gone out. Alice named
/// him winner and is waiting for him — and is told, as is nobody else (nobody else knows).
/// It used to tell nobody: Alice showed him "connecting" until her signal ran out.
#[tokio::test]
async fn hanging_up_a_join_before_our_offers_tells_the_coordinator() {
    let _device = crate::test_device::share().await;
    let (t, nonce) = bob_answered().await;
    t.bob.won(&t.g, &nonce).await;
    group_call_hangup_inner(&t.bob.inner).await.unwrap();
    assert!(t.bob.inner.lock().await.group_claiming.is_none());
    assert_eq!(
        t.terminals_for(&t.alice).await,
        [CallTerminalReason::DeclinedHere],
        "the coordinator was not told"
    );
    assert!(t.terminals_for(&t.carol).await.is_empty());
}

/// Once our offers may be out, the join itself tells every member (`leave_unjoined`, from
/// `finish_group_call_accept`): the hang-up does not tell the coordinator a second time.
#[tokio::test]
async fn hanging_up_once_our_offers_are_out_leaves_it_to_the_join() {
    let _device = crate::test_device::share().await;
    let (t, nonce) = bob_answered().await;
    t.bob.won(&t.g, &nonce).await;
    t.bob
        .inner
        .lock()
        .await
        .group_claiming
        .as_mut()
        .unwrap()
        .offers_out = true;
    group_call_hangup_inner(&t.bob.inner).await.unwrap();
    assert!(t.terminals_for(&t.alice).await.is_empty());
}

/// **A5.** Bob won, and his network stopped answering while he warms the members' rosters
/// for his offers (a dead pooled connection: nothing comes back, and the HTTP client sets
/// no timeout of its own). The join gives up within its bound, as a failed join: the claim
/// gone, the call ended here, and Alice — the only one who knows of the answer — told. It
/// used to wait as long as the connection did, the account busy all the while.
#[tokio::test]
async fn a_join_whose_warm_up_does_not_finish_fails_and_tells_the_coordinator() {
    let _device = crate::test_device::share().await;
    let (t, nonce) = bob_answered().await;
    t.bob.inner.lock().await.multi_device = true;
    t.bob.asked.set_net(Net::BlackHole);
    // The winner branch, as Bob's delivery loop runs it: it returns once the join is up or
    // has failed. Waited on for three times the join's own bound (15 s) — a dead connection
    // holds ten minutes here.
    let ran = tokio::time::timeout(
        Duration::from_secs(45),
        handle_group_answer_signal(&t.bob.inner, &t.bob.client, t.winner(&nonce)),
    )
    .await;
    assert!(ran.is_ok(), "the join hung on its warm-up");
    {
        let s = t.bob.inner.lock().await;
        assert!(s.group_claiming.is_none(), "the join is still held");
        assert!(s.group_call.is_none());
    }
    assert_eq!(
        t.terminals_for(&t.alice).await,
        [CallTerminalReason::TransportError],
        "the coordinator was not told"
    );
    assert!(t.terminals_for(&t.carol).await.is_empty());
}
