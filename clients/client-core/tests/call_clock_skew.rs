//! Calls between devices whose clocks disagree.
//!
//! Reported 2026-11 as a platform bug — "Linux → Windows doesn't ring; Windows → Linux
//! rings, but when I pick up it connects forever and Windows keeps dialling" — and it was
//! neither platform. One of the two machines kept time a little behind the other, every
//! call deadline is an absolute time, and each end judged the other's deadlines on its own
//! wall clock with five seconds of slack.
//!
//! These tests put a real relay between two real accounts and give each *device* its own
//! clock, however far out, by running its half of the exchange inside
//! [`relayclock::with_offset`]: in there the device stamps and judges on its own slow or
//! fast clock, and holds the reading of the relay's clock it would have taken. The relay
//! itself keeps real time, exactly as in production.

use client_core::callstate::{
    valid_control_expiry, valid_offer_deadline, valid_signal_deadline, CallRegistry,
    CallTerminalReason, OfferDecision, CALL_CLOCK_SKEW_SECS, CALL_RING_TIMEOUT_SECS,
    CALL_SIGNAL_TTL_SECS,
};
use client_core::relayclock::{device_now, with_offset};
use client_core::{Client, Decoded, InboundEvent};
use crypto_core::{create_account_with_username, Account};

mod common;
use common::spawn_relay;

fn id(byte: u8) -> String {
    format!("{byte:02x}").repeat(16)
}

fn real_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Everything a device checks about an offer's deadlines before it will ring — the
/// shell's `valid_offer_shape` followed by the registry — on that device's own clock.
fn ring_decision(
    created_at: u64,
    ring_expires_at: u64,
    expires_at: u64,
    now: u64,
) -> OfferDecision {
    if !(valid_offer_deadline(created_at, ring_expires_at)
        && valid_signal_deadline(created_at, expires_at)
        && valid_control_expiry(expires_at, now)
        && ring_expires_at <= expires_at)
    {
        return OfferDecision::Invalid;
    }
    CallRegistry::default().receive_offer(&id(1), &id(2), created_at, ring_expires_at, now, 0)
}

/// Drain `account`'s mailbox as the device it is: one whose clock runs `offset` seconds
/// behind the relay's. Frames are fetched as usual and decoded on that device's clock.
async fn drain_as(client: &Client, account: &mut Account, offset: i64) -> Vec<InboundEvent> {
    let mut sub = client.subscribe(account).await.unwrap();
    let mut events = Vec::new();
    while let Some(frame) = sub.next_frame().await.unwrap() {
        match with_offset(offset, || client_core::decode_frame(&frame, account)) {
            Decoded::Ready => break,
            Decoded::Event { event, ack_msg_id } => {
                sub.ack(&ack_msg_id).await.unwrap();
                events.push(event);
            }
            Decoded::Ignore {
                ack_msg_id: Some(id),
                ..
            } => sub.ack(&id).await.unwrap(),
            Decoded::Ignore {
                ack_msg_id: None, ..
            } => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    sub.close().await;
    events
}

/// One whole call — offer, ring, answer, winner, hang-up — between a caller whose clock is
/// `caller_offset` seconds behind the relay's and a callee whose clock is `callee_offset`
/// behind it (negative: ahead). Every deadline must be acceptable to the device that
/// receives it, judged on that device's own clock.
async fn a_call_connects(caller_offset: i64, callee_offset: i64) {
    let case = format!("caller {caller_offset}s behind the relay, callee {callee_offset}s");
    let (base, ws, _state) = spawn_relay().await;
    let pinned = Client::fetch_kt_pubkey(&base, None).await.unwrap();
    let client = Client::new(&base, &ws, &pinned);

    let (mut caller, _) = create_account_with_username("alice", "Alice-Password-123!").unwrap();
    let (mut callee, _) = create_account_with_username("bob", "Bob-Password-456!").unwrap();
    client.register(&mut caller, 5).await.unwrap();
    client.register(&mut callee, 5).await.unwrap();
    let callee_contact = client.add_contact(&mut caller, "bob").await.unwrap();
    let callee_mailbox = client.device_mailbox("bob", "0").unwrap();
    let (call, offer_id, nonce) = (id(0x10), id(0x11), id(0x12));
    let ticket = client_core::call::CallTicket::mint();

    // ── The caller rings, stamping every deadline from its own clock. ──
    let offer = with_offset(caller_offset, || {
        let now = device_now();
        client
            .prepare_call_offer_v2(
                &mut caller,
                &callee_contact,
                &call,
                &offer_id,
                &ticket.call_id,
                &ticket.key_b64,
                now,
                now + CALL_RING_TIMEOUT_SECS,
                now + CALL_SIGNAL_TTL_SECS,
                "0",
                "",
            )
            .unwrap_or_else(|e| panic!("{case}: the caller could not even seal its offer: {e}"))
    });
    // What the relay is asked to hold it until is on the RELAY's clock: one signal
    // lifetime from now, wherever the caller thinks "now" is. Unconverted, a caller a
    // minute or more slow hands the relay an envelope that has already expired, and the
    // relay drops it without a word — the call rings nobody and nothing says why.
    let relay_expiry = offer.expires_at.expect("a call offer names its own expiry");
    assert!(
        (relay_expiry as i64 - (real_now() + CALL_SIGNAL_TTL_SECS) as i64).abs() <= 2,
        "{case}: the relay was given {relay_expiry}, {}s from its own now",
        relay_expiry as i64 - real_now() as i64
    );
    client.post_envelope(&offer).await.unwrap();

    // ── The callee's device receives it and decides whether to ring. ──
    let inbox = drain_as(&client, &mut callee, callee_offset).await;
    let (caller_key, caller_mailbox, created_at, ring_expires_at, expires_at) = inbox
        .iter()
        .find_map(|event| match event {
            InboundEvent::CallOfferedV2 {
                sender_identity_key,
                reply_to_mailbox,
                created_at,
                ring_expires_at,
                expires_at,
                ..
            } => Some((
                sender_identity_key.clone(),
                reply_to_mailbox.clone(),
                *created_at,
                *ring_expires_at,
                *expires_at,
            )),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{case}: the offer never reached the callee"));
    let callee_now = with_offset(callee_offset, device_now);
    assert_eq!(
        ring_decision(created_at, ring_expires_at, expires_at, callee_now),
        OfferDecision::Ring,
        "{case}: the callee must ring (it sees the offer as created {}s ago, ring ending in {}s)",
        callee_now as i64 - created_at as i64,
        ring_expires_at as i64 - callee_now as i64,
    );
    // And it rings for the whole window, not what is left of it after a clock mismatch
    // has been subtracted: the caller will wait the full ring, so must the callee.
    // (A loose bound: it has to tell "the whole window" from "the window less the
    // skew" — tens of seconds — not time the relay round trip on a busy machine.)
    let ring_left = ring_expires_at as i64 - callee_now as i64;
    assert!(
        (CALL_RING_TIMEOUT_SECS as i64 - ring_left).abs() <= 8,
        "{case}: {ring_left}s of a {CALL_RING_TIMEOUT_SECS}s ring left on arrival"
    );

    // ── The callee answers: a claim, back to the exact device that rang. ──
    let claim = with_offset(callee_offset, || {
        client
            .prepare_call_answer_claim_v2_to_mailbox(
                &mut callee,
                &caller_key,
                &caller_mailbox,
                &call,
                &offer_id,
                &nonce,
                "0",
                &callee_mailbox,
                device_now() + CALL_SIGNAL_TTL_SECS,
            )
            .unwrap()
    });
    client.post_envelope(&claim).await.unwrap();

    // ── The caller must accept that claim, or it never names a winner: the callee sits
    //    on "connecting" and the caller goes on ringing out. ──
    let inbox = drain_as(&client, &mut caller, caller_offset).await;
    let claim_expiry = inbox
        .iter()
        .find_map(|event| match event {
            InboundEvent::CallAnswerClaimedV2 { expires_at, .. } => Some(*expires_at),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{case}: the answer never reached the caller"));
    let caller_now = with_offset(caller_offset, device_now);
    assert!(
        valid_control_expiry(claim_expiry, caller_now),
        "{case}: the caller refuses the answer — its expiry is {}s from the caller's now",
        claim_expiry as i64 - caller_now as i64
    );

    // ── Winner back to the callee, then a hang-up: both judged on the callee's clock. ──
    let (winner, terminal) = with_offset(caller_offset, || {
        let expires_at = device_now() + CALL_SIGNAL_TTL_SECS;
        let winner = client
            .prepare_call_winner_v2_to_mailbox(
                &mut caller,
                &callee_contact.identity_key,
                &callee_mailbox,
                &call,
                &offer_id,
                &nonce,
                "0",
                expires_at,
            )
            .unwrap();
        let terminal = client
            .prepare_call_terminal_v2(
                &mut caller,
                &callee_contact,
                &call,
                &offer_id,
                CallTerminalReason::CallerCancelled,
                "0",
                expires_at,
            )
            .unwrap();
        (winner, terminal)
    });
    client.post_envelope(&winner).await.unwrap();
    client.post_envelope(&terminal).await.unwrap();
    let inbox = drain_as(&client, &mut callee, callee_offset).await;
    let callee_now = with_offset(callee_offset, device_now);
    let mut seen = (false, false);
    for event in &inbox {
        match event {
            InboundEvent::CallWinnerV2 { expires_at, .. } => {
                assert!(
                    valid_control_expiry(*expires_at, callee_now),
                    "{case}: the callee refuses the winner"
                );
                seen.0 = true;
            }
            InboundEvent::CallTerminalV2 { expires_at, .. } => {
                assert!(
                    valid_control_expiry(*expires_at, callee_now),
                    "{case}: the callee refuses the hang-up, and rings on"
                );
                seen.1 = true;
            }
            _ => {}
        }
    }
    assert_eq!(
        seen,
        (true, true),
        "{case}: winner and hang-up both delivered"
    );
}

/// The report, as a test: the callee's machine is half a minute slow.
#[tokio::test]
async fn a_callee_with_a_slow_clock_is_rung() {
    a_call_connects(0, 30).await;
}

/// The other half of the report: the *caller's* machine is the slow one. The callee
/// rang even before the fix — what failed was the answer on the way back.
#[tokio::test]
async fn a_caller_with_a_slow_clock_gets_its_call_answered() {
    a_call_connects(30, 0).await;
}

/// Neither direction, nor the size of the disagreement, may matter: a few seconds, a
/// minute or two, a dual-boot machine a whole timezone out, both devices wrong in
/// opposite directions.
#[tokio::test]
async fn calls_connect_whatever_the_two_clocks_say() {
    for (caller, callee) in [
        (0, 0),
        (0, -30),
        (-30, 0),
        (8, -8),
        (120, 0),
        (0, 120),
        (-300, 45),
        (7_200, -7_200),
        (-10_800, 0),
    ] {
        a_call_connects(caller, callee).await;
    }
}

/// What the two reported symptoms were, stated on raw wall clocks — the comparison the
/// code used to make. Kept as a test so the reason for the conversion stays checkable:
/// if this ever stops failing in exactly this shape, the description in `relayclock` is
/// no longer the description of anything.
#[test]
fn raw_wall_clocks_fail_in_exactly_the_reported_way() {
    // Any disagreement past the allowance. (It was five seconds when this was reported.)
    let skew = CALL_CLOCK_SKEW_SECS + 5;
    let t = 1_800_000_000u64; // the relay's — and the fast device's — now
    let slow_now = t - skew; // the slow device's now, at the same instant

    // "Linux → Windows doesn't ring": the fast device stamps an offer, the slow one
    // judges it. It was created in that device's future, so it is malformed.
    assert_eq!(
        ring_decision(
            t,
            t + CALL_RING_TIMEOUT_SECS,
            t + CALL_SIGNAL_TTL_SECS,
            slow_now
        ),
        OfferDecision::Invalid,
    );

    // "Windows → Linux does ring…": the slow device's offer is merely a little old.
    assert_eq!(
        ring_decision(
            slow_now,
            slow_now + CALL_RING_TIMEOUT_SECS,
            slow_now + CALL_SIGNAL_TTL_SECS,
            t
        ),
        OfferDecision::Ring,
    );
    // "…but connects forever": the answer is stamped by the fast device and judged by
    // the slow caller, for which it expires further ahead than any signal may live. The
    // claim is refused, no winner is sent, and each side waits for the other.
    assert!(!valid_control_expiry(t + CALL_SIGNAL_TTL_SECS, slow_now));

    // The same three judgements once both devices speak relay time: each device reads
    // every deadline as if it had been stamped on its own clock.
    let as_the_slow_device_reads = |relay_time: u64| relay_time - skew;
    assert_eq!(
        ring_decision(
            as_the_slow_device_reads(t),
            as_the_slow_device_reads(t + CALL_RING_TIMEOUT_SECS),
            as_the_slow_device_reads(t + CALL_SIGNAL_TTL_SECS),
            slow_now
        ),
        OfferDecision::Ring,
    );
    assert!(valid_control_expiry(
        as_the_slow_device_reads(t + CALL_SIGNAL_TTL_SECS),
        slow_now
    ));
}
