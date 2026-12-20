//! Starting a group call — this device rings it and coordinates it — from its offers going
//! out to its call being installed.
//!
//! The offers are posted before `spawn_group_call` opens the audio and installs the call,
//! and the call's answer arbiters live on the installed call. A member who answered fast
//! (or while the coordinator's first call waited on Android's microphone prompt) had its
//! claim land in between: no call, so `handle_group_answer_signal` dropped it, no winner was
//! ever sent, and the member sat on "connecting" until its claim expired. Now the start is
//! in the session from just before the offers go out (`Session::group_starting`): such a
//! claim is held, verbatim and bounded, and decided by the ordinary handler once the call
//! is installed — every check still made once, against real call state (the 1:1 E-6). A
//! start that does not come up — hung up, the system's End, failed — ends the call for
//! everyone it rang with the coordinator's terminal, which is also the answer to any claim
//! that was waiting; and the call is installed only by taking the start, so an end
//! meanwhile wins.

use crate::state::GroupStarting;
use crate::*;

/// `group_call_start_inner` from the offers going out to the call being installed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_offered_group_call(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    group_id: &str,
    group_name: String,
    call_instance: &str,
    ring_id: &str,
    ring_handle: &str,
    coordinator: GroupCoordinator,
    deadline: GroupRingDeadline,
    my_key: String,
    others: &[client_core::GroupMember],
) -> Result<super::group_join::Installed, String> {
    let created_at = deadline.created_at;
    let my_tickets = super::group_control::send_offers_for_group(
        inner,
        client,
        group_id,
        call_instance,
        ring_id,
        &coordinator,
        deadline,
        others,
    )
    .await?;
    {
        let mut s = inner.lock().await;
        call_still_live(&s, client, call_instance)?;
        let retention = call_retention_secs(&s); // before `s.calls()` borrows mutably
        let _ = s.calls().registry.receive_offer(
            call_instance,
            ring_id,
            deadline.created_at,
            deadline.ring_expires_at,
            created_at,
            retention,
        );
        let _ = s.calls().registry.transition(
            call_instance,
            ring_id,
            client_core::callstate::CallPhase::Winner,
            created_at,
        );
        s.persist()?;
    }
    eng().emit(
        "group_call",
        serde_json::json!({ "kind": "outgoing", "group_id": group_id, "name": group_name }),
    );
    eng().start_system_call(ring_handle, &group_name, false, false);
    super::group::spawn_group_call(
        inner,
        client,
        group_id.to_string(),
        group_name,
        call_instance.to_string(),
        ring_id.to_string(),
        ring_handle.to_string(),
        coordinator,
        deadline,
        my_key,
        my_tickets,
        super::group_join::GroupSetup::Start,
    )
    .await
}

/// The start of a group call this device coordinates, recorded before its offers go out.
pub(crate) fn begin_start(
    s: &mut Session,
    group_id: &str,
    call_instance: &str,
    ring_id: &str,
    ring_handle: &str,
    coordinator: &GroupCoordinator,
) {
    s.group_starting = Some(GroupStarting {
        group_id: group_id.into(),
        call_instance: call_instance.into(),
        ring_id: ring_id.into(),
        ring_handle: ring_handle.into(),
        coordinator: coordinator.clone(),
        mute: crate::call::switches::Mute::new(Arc::new(std::sync::atomic::AtomicBool::new(false))),
        claims: Vec::new(),
    });
}

/// A member's answer claim for the call being started, which has no arbiter yet: held for
/// when it has. Whether it is held — `false` for a claim for any other call, or once
/// [`MAX_BUFFERED_CLAIMS`] are. Holding decides nothing and trusts nothing: the claim is
/// handled from the top when the call is up.
pub(crate) fn hold_early_claim(s: &mut Session, claim: client_core::InboundEvent) -> bool {
    let client_core::InboundEvent::GroupCallAnswerClaimedV2 {
        group_id,
        call_instance_id,
        ring_id,
        ..
    } = &claim
    else {
        return false;
    };
    let Some(start) = s.group_starting.as_mut().filter(|start| {
        start.group_id == *group_id
            && start.call_instance == *call_instance_id
            && start.ring_id == *ring_id
    }) else {
        return false;
    };
    if start.claims.len() >= MAX_BUFFERED_CLAIMS {
        crate::diag!("[call] group answer claim DROPPED: the start's claim buffer is full");
        return false;
    }
    start.claims.push(claim);
    true
}

/// Decide the claims a start held, now that its call — and its arbiters — exist.
pub(crate) async fn decide_held_claims(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    claims: Vec<client_core::InboundEvent>,
) {
    for claim in claims {
        super::group_signal::handle_group_answer_signal(inner, client, claim).await;
    }
}

/// End a start that will not come up, `reason` the coordinator's: its system call down, the
/// terminal written, and every member it rang told — the coordinator's terminal ends the
/// call for each of them, ringing or waiting on a claim alike. The offers may still be on
/// their way; a terminal that overtakes its offer is kept as a tombstone, so the late offer
/// never rings. Nothing is said when the keys are gone (the vault locked).
pub(crate) fn end_start(
    client: Option<&Arc<Client>>,
    s: &mut Session,
    start: GroupStarting,
    reason: client_core::callstate::CallTerminalReason,
) {
    eng().end_system_call(&start.ring_handle, disconnect_cause(reason));
    let _ = record_call_terminal(s, &start.call_instance, &start.ring_id, reason);
    if let Some(client) = client.filter(|client| is_current(s, client)) {
        super::group_control::send_group_call_terminal_everywhere(
            client,
            s,
            &start.group_id,
            &start.call_instance,
            &start.ring_id,
            &start.coordinator,
            reason,
        );
    }
    if !start.claims.is_empty() {
        crate::diag!(
            "[call] group call ended before it was up, holding {} answer claim(s) — their \
             devices are told by the coordinator's terminal",
            start.claims.len()
        );
    }
    log_group_call_event(s, &start.group_id, "📞 Unanswered group call");
}

/// The start of `call_instance` failed after its offers went out (the room, the audio — on
/// Android the microphone permission refused): end it for everyone, unless something else
/// already did (a hang-up or the vault locking took the start, and dealt with it).
pub(crate) fn abandon_start(client: &Arc<Client>, s: &mut Session, call_instance: &str) {
    if let Some(start) = s
        .group_starting
        .take_if(|start| start.call_instance == call_instance)
    {
        end_start(
            Some(client),
            s,
            start,
            client_core::callstate::CallTerminalReason::TransportError,
        );
    }
}
