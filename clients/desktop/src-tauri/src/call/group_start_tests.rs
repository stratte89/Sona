//! Starting a group call (`group_start`): a member's answer claim that beats the
//! coordinator's own call being installed, and a start that does not come up. Alice rings
//! Bob and Carol, all three real accounts: what Alice sends them is sealed for real and
//! opened by them.

use super::group_join::{install_group_call, GroupSetup};
use super::group_signal::handle_group_answer_signal;
use super::group_start::{abandon_start, begin_start, decide_held_claims};
use super::group_test_mesh::Group;
use super::group_test_mesh::*;
use crate::call::system::switches_tests::a_group_call;
use crate::*;
use client_core::callstate::{random_call_id, CallTerminalReason, CALL_RING_TIMEOUT_SECS};

struct Trio {
    g: Group,
    alice: Device,
    bob: Device,
    carol: Device,
    ring_handle: String,
}

/// Alice's group with Bob and Carol, Alice holding sessions to both, and Alice starting a
/// call: her offers are on their way and her call is not installed yet.
async fn starting() -> Trio {
    let mut alice = account("alice");
    let (mut bob, mut carol) = (account("bob"), account("carol"));
    for member in [&mut bob, &mut carol] {
        let bundle = member.ratchet().create_bundle();
        alice.ratchet().establish_outbound(&bundle).unwrap();
    }
    let keys = [&alice, &bob, &carol].map(|a| a.ratchet_ref().identity_key());
    let g = group_with(
        &alice,
        &[("bob", &keys[1]), ("carol", &keys[2])],
        CALL_RING_TIMEOUT_SECS,
    );
    let t = Trio {
        alice: device_with(&g, alice, &keys[0]),
        bob: device_with(&g, bob, &keys[1]),
        carol: device_with(&g, carol, &keys[2]),
        ring_handle: random_call_id(),
        g,
    };
    // What `group_call_start_inner` does before its offers go out, and after.
    begin_start(
        &mut *t.alice.inner.lock().await,
        &t.g.group_id,
        &t.g.ring.call_instance,
        &t.g.ring.ring_id,
        &t.ring_handle,
        &t.g.ring.coordinator,
    );
    eng().start_system_call(&t.ring_handle, "G", false, false);
    t
}

impl Trio {
    /// A member's answer claim for Alice's ring, as the delivery loop hands it to Alice.
    fn claim(&self, member: &Device, username: &str, nonce: &str) -> InboundEvent {
        let mailboxes = Client::new("http://127.0.0.1:1", "ws://127.0.0.1:1/v1/ws", "");
        InboundEvent::GroupCallAnswerClaimedV2 {
            sender_identity_key: member.key.clone(),
            group_id: self.g.group_id.clone(),
            call_instance_id: self.g.ring.call_instance.clone(),
            ring_id: self.g.ring.ring_id.clone(),
            claim_nonce: nonce.into(),
            answering_device_id: "0".into(),
            reply_to_mailbox: mailboxes.device_mailbox(username, "0").unwrap(),
            expires_at: self.g.ring.deadline.expires_at,
        }
    }

    async fn to_alice(&self, event: InboundEvent) {
        handle_group_answer_signal(&self.alice.inner, &self.alice.client, event).await;
    }

    /// `spawn_group_call` installing Alice's call (the audio aside), and deciding what was
    /// held for it, as `group_call_start_inner` does next.
    async fn install(&self) -> Result<(), String> {
        let mut call = a_group_call(&self.ring_handle, crate::call::switches::CallMedia::inert());
        call.call_instance = self.g.ring.call_instance.clone();
        call.ring_id = self.g.ring.ring_id.clone();
        call.group_id = self.g.group_id.clone();
        call.coordinator = self.g.ring.coordinator.clone();
        call.deadline = self.g.ring.deadline;
        call.my_key = self.alice.key.clone();
        let installed = install_group_call(
            &mut *self.alice.inner.lock().await,
            &self.alice.client,
            call,
            &GroupSetup::Start,
        )?;
        decide_held_claims(&self.alice.inner, &self.alice.client, installed.claims).await;
        Ok(())
    }

    /// What Alice has queued for `member`, opened by it.
    async fn told(&self, member: &Device) -> Vec<InboundEvent> {
        let mut seen = Vec::new();
        for envelope in self.alice.controls().await {
            if let Some(event) = member.open(&envelope).await {
                seen.push(event);
            }
        }
        seen
    }
}

/// Whether these events name `nonce` as the winner.
fn won(events: &[InboundEvent], nonce: &str) -> bool {
    events.iter().any(|e| {
        matches!(e, InboundEvent::GroupCallWinnerV2 { claim_nonce, winner_device_id, .. }
            if claim_nonce == nonce && winner_device_id == "0")
    })
}

/// The fault: Bob answers before Alice's own call is installed. His claim used to be
/// dropped (no call, no arbiter), no winner was ever sent, and Bob sat on "connecting" until
/// his claim expired. It is held, and decided — Bob named winner — once the call is up.
#[tokio::test]
async fn a_claim_that_beats_the_coordinators_call_is_honoured_when_it_is_up() {
    let t = starting().await;
    let nonce = random_call_id();
    t.to_alice(t.claim(&t.bob, "bob", &nonce)).await;
    assert!(
        t.told(&t.bob).await.is_empty(),
        "decided before the call was up"
    );
    t.install().await.unwrap();
    assert!(
        won(&t.told(&t.bob).await, &nonce),
        "Bob was never named winner"
    );
}

/// Two members answer before the call is up: both are decided.
#[tokio::test]
async fn two_members_early_claims_are_both_decided() {
    let t = starting().await;
    let (bobs, carols) = (random_call_id(), random_call_id());
    t.to_alice(t.claim(&t.bob, "bob", &bobs)).await;
    t.to_alice(t.claim(&t.carol, "carol", &carols)).await;
    t.install().await.unwrap();
    assert!(won(&t.told(&t.bob).await, &bobs));
    assert!(won(&t.told(&t.carol).await, &carols));
}

/// Claims for any other call are not held, and the hold is bounded.
#[tokio::test]
async fn only_this_calls_claims_are_held_and_not_without_end() {
    let t = starting().await;
    let mut other = t.claim(&t.bob, "bob", &random_call_id());
    if let InboundEvent::GroupCallAnswerClaimedV2 {
        call_instance_id, ..
    } = &mut other
    {
        *call_instance_id = random_call_id();
    }
    t.to_alice(other).await;
    let held = |t: &Trio| {
        let inner = t.alice.inner.clone();
        async move {
            inner
                .lock()
                .await
                .group_starting
                .as_ref()
                .unwrap()
                .claims
                .len()
        }
    };
    assert_eq!(held(&t).await, 0, "another call's claim was held");
    for _ in 0..(MAX_BUFFERED_CLAIMS + 4) {
        t.to_alice(t.claim(&t.bob, "bob", &random_call_id())).await;
    }
    assert_eq!(held(&t).await, MAX_BUFFERED_CLAIMS);
}

/// The start does not come up — Alice hangs up while it is being set up, or it fails (the
/// room, the audio; on Android the microphone permission refused) — with Bob's claim
/// waiting. Bob is told: the coordinator's terminal reaches him, and his claim ends there
/// instead of running out on "connecting". Alice's system call comes down, and her call is
/// never installed after the end.
#[tokio::test]
async fn a_claim_for_a_start_that_does_not_come_up_is_answered() {
    let _device = crate::test_device::share().await;
    for how in ["hang-up", "failed"] {
        let t = starting().await;
        // Bob was rung, answered, and is waiting for Alice's winner.
        t.bob.rung(&t.g, &ticket()).await;
        let nonce = t.bob.answered().await;
        t.to_alice(t.claim(&t.bob, "bob", &nonce)).await;
        match how {
            "hang-up" => {
                let _ = group_call_hangup_inner(&t.alice.inner).await;
            }
            _ => abandon_start(
                &t.alice.client,
                &mut *t.alice.inner.lock().await,
                &t.g.ring.call_instance,
            ),
        }
        assert!(t.alice.inner.lock().await.group_starting.is_none(), "{how}");
        assert!(!eng().system_calls().contains(&t.ring_handle), "{how}");
        assert!(t.install().await.is_err(), "{how}: installed after the end");
        let told = t.told(&t.bob).await;
        let end = told
            .into_iter()
            .find(|e| matches!(e, InboundEvent::GroupCallTerminalV2 { .. }))
            .unwrap_or_else(|| panic!("{how}: Bob was never told"));
        assert!(
            matches!(&end, InboundEvent::GroupCallTerminalV2 { reason, .. }
            if *reason == if how == "hang-up" {
                CallTerminalReason::CallerCancelled
            } else {
                CallTerminalReason::TransportError
            }),
            "{how}: {end:?}"
        );
        handle_group_answer_signal(&t.bob.inner, &t.bob.client, end).await;
        assert!(
            t.bob.inner.lock().await.group_claiming.is_none(),
            "{how}: Bob still waiting"
        );
        assert!(!won(&t.told(&t.bob).await, &nonce), "{how}");
    }
}

/// The vault locking while the call is being started ends the start (nothing can be sent
/// any more — the keys are gone): its system call comes down and the call never installs.
#[tokio::test]
async fn locking_while_a_call_is_started_ends_it() {
    let t = starting().await;
    do_lock(&t.alice.inner).await;
    assert!(t.alice.inner.lock().await.group_starting.is_none());
    assert!(!eng().system_calls().contains(&t.ring_handle));
    assert!(t.install().await.is_err());
}

/// **A4, the coordinator's side.** Bob won his answer and then ends his join before it is
/// up (he hung up, or it failed), and says so. Alice stops waiting for him: his answer no
/// longer counts as a member still joining when her ring runs out with nobody connected
/// (`spawn_group_no_answer_timeout` reads exactly this). A decline from another of Bob's
/// devices does not end the winner's join.
#[tokio::test]
async fn a_winner_that_ends_its_join_is_not_waited_for() {
    let t = starting().await;
    t.install().await.unwrap();
    let nonce = random_call_id();
    t.to_alice(t.claim(&t.bob, "bob", &nonce)).await;
    assert!(won(&t.told(&t.bob).await, &nonce));
    let waiting = |t: &Trio| {
        let (inner, bob) = (t.alice.inner.clone(), t.bob.key.clone());
        async move {
            inner
                .lock()
                .await
                .group_call
                .as_ref()
                .unwrap()
                .answer_arbiters
                .contains_key(&bob)
        }
    };
    assert!(waiting(&t).await);
    // Bob has a desktop too, in his verified roster.
    const DESKTOP: &str = "m-key-bob-desktop";
    const DESKTOP_ID: &str = "b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0";
    let devices = [("0", t.bob.key.as_str()), (DESKTOP_ID, DESKTOP)]
        .map(|(device_id, key)| client_core::history::RosterDevice {
            device_id: device_id.into(),
            identity_key: key.into(),
            signing_key: String::new(),
        })
        .to_vec();
    t.alice
        .inner
        .lock()
        .await
        .history
        .pin_roster("bob", 1, 1, &t.bob.key, devices)
        .unwrap();
    let mut elsewhere = terminal(&t.g, DESKTOP, CallTerminalReason::DeclinedHere);
    if let InboundEvent::GroupCallTerminalV2 {
        actor_device_id, ..
    } = &mut elsewhere
    {
        *actor_device_id = DESKTOP_ID.into();
    }
    t.to_alice(elsewhere).await;
    assert!(waiting(&t).await, "another device's decline ended the join");
    t.to_alice(terminal(
        &t.g,
        &t.bob.key,
        CallTerminalReason::TransportError,
    ))
    .await;
    assert!(!waiting(&t).await, "still waiting for a join that ended");
}
