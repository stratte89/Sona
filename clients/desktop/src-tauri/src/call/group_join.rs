//! Joining a group call this device answered: from the coordinator naming it winner to
//! the call being installed.
//!
//! That stretch is seconds long — every member's roster is warmed, our offers posted and
//! audio started, all with the session lock released — and the device used to spend it
//! holding no group state at all. Now the won claim stays in `Session::group_claiming`
//! (`PendingGroupClaim::won`) until [`install_group_call`] takes it, so every path that acts
//! on a claim acts on a call being joined too: an offer from another member is collected
//! for it rather than ringing again (`group_offer.rs`), the account is busy to any other
//! call, and a hang-up, Telecom's End, a hold, the vault locking or the coordinator ending
//! the call find it. The 1:1 twin is `Session::answering`.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;

use crate::call::switches::Mute;
use crate::*;

/// Every pair ticket held for a call while it rang, was claimed and was joined: sender
/// device key → (username, call_id, key_b64).
pub(crate) type HeldOffers = HashMap<String, (String, String, String)>;

/// What a join that lost its claim says: something else ended the call meanwhile (and
/// took care of the system call and the page).
pub(crate) const JOIN_ENDED: &str = "the group call ended while it was being joined";
/// What a start that lost its `group_starting` says (see `group_start`).
pub(crate) const START_ENDED: &str = "the group call ended while it was being started";

/// What an installed call still has to act on: the tickets held for a joined call, and the
/// answer claims held for a call we rang.
pub(crate) struct Installed {
    pub(crate) offers: HeldOffers,
    pub(crate) claims: Vec<client_core::InboundEvent>,
    /// Which install of the call this is (`GroupCallCtl::install`).
    pub(crate) install: u64,
}

/// How a group call being set up came to be — the group twin of the 1:1 [`Setup`].
pub(crate) enum GroupSetup {
    /// We rang it. `CallSlot` holds the account meanwhile, and the call is installed only
    /// by taking its `group_starting` (`group_start`).
    Start,
    /// We answered and won: installed only by taking this won claim out of
    /// `group_claiming`.
    Join { claim_nonce: String },
    /// We are getting back into a call that runs without us (`group_rejoin`): `CallSlot`
    /// holds the account meanwhile. Installed unless the call is known to be over by then.
    Rejoin,
}

/// The won claim a join is for, while it is still there.
pub(crate) fn won_claim<'a>(
    s: &'a Session,
    call_instance: &str,
    claim_nonce: &str,
) -> Option<&'a PendingGroupClaim> {
    s.group_claiming.as_ref().filter(|claim| {
        claim.won.is_some()
            && claim.claim_nonce == claim_nonce
            && claim.offer.call_instance == call_instance
    })
}

/// The microphone mute a group call starts with: a new one for a call we ring; for one we
/// joined, the one its won claim has held since the win — so a mute pressed, or a hold
/// taken by a cellular call, while it was being joined is what its engine starts reading.
/// `Err` when the join's claim is gone: the call ended before it was set up.
pub(crate) fn starting_mute(
    s: &Session,
    call_instance: &str,
    setup: &GroupSetup,
) -> Result<Mute, String> {
    match setup {
        GroupSetup::Start => s
            .group_starting
            .as_ref()
            .filter(|start| start.call_instance == call_instance)
            .map(|start| start.mute.clone())
            .ok_or_else(|| START_ENDED.to_string()),
        GroupSetup::Join { claim_nonce } => won_claim(s, call_instance, claim_nonce)
            .and_then(|claim| claim.won.clone())
            .ok_or_else(|| JOIN_ENDED.to_string()),
        GroupSetup::Rejoin => Ok(Mute::new(Arc::new(AtomicBool::new(false)))),
    }
}

/// What the members' devices advertised for a group call (`gshare1`), as it starts: for one
/// we joined, its won claim's — the very handle every offer that arrived while it rang, was
/// claimed or is still being joined is learnt into (`group_offer.rs`), so an offer that lands
/// after this, before the install, is not lost; for a call we ring, nothing yet.
pub(crate) fn starting_caps(
    s: &Session,
    call_instance: &str,
    setup: &GroupSetup,
) -> client_core::groupshare::PeerCaps {
    match setup {
        GroupSetup::Start | GroupSetup::Rejoin => Default::default(),
        GroupSetup::Join { claim_nonce } => won_claim(s, call_instance, claim_nonce)
            .map(|claim| claim.offer.peer_caps.clone())
            .unwrap_or_default(),
    }
}

/// Install a group call whose engine is already running: the last step of
/// `spawn_group_call`, under its lock. Refused — and the engine stopped — if the call
/// ended meanwhile (a terminal, the vault locking: `call_still_live`), if another call is
/// there, or, for a join, if its won claim is gone: whatever took it (a hang-up, Telecom's
/// End, the vault locking, the coordinator ending the call, a sibling's outcome) ended the
/// call; for a call we rang, if its start is gone — a hang-up or the vault locking ended it.
/// Returns what was held for the call: every member's offer that arrived while it rang, was
/// claimed or was being joined, or the answer claims that beat a call we rang.
pub(crate) fn install_group_call(
    s: &mut Session,
    client: &Arc<Client>,
    mut call: GroupCallCtl,
    setup: &GroupSetup,
) -> Result<Installed, String> {
    let refuse = |call: GroupCallCtl, error: String| {
        let _ = call.stop.send(true);
        Err(error)
    };
    let live = match setup {
        // Our ring of a call we come back to is over here (we declined it, missed it, left
        // it) and stays so — that tombstone is not this call's word. Its coordinator's is.
        GroupSetup::Rejoin if s.group_seen.is_over(&call.call_instance) => {
            Err(super::group_rejoin::CALL_OVER.to_string())
        }
        GroupSetup::Rejoin if !is_current(s, client) => Err("not configured".to_string()),
        GroupSetup::Rejoin if s.account.is_none() => Err("locked".to_string()),
        GroupSetup::Rejoin => Ok(()),
        _ => call_still_live(s, client, &call.call_instance),
    };
    if let Err(error) = live {
        return refuse(call, error);
    }
    // Never over a call that is there: one call at a time is what everything else leans on.
    if s.group_call.is_some() || s.call.is_some() {
        crate::diag!("[call] group call NOT installed: another call holds the slot");
        return refuse(call, "another call is in progress".into());
    }
    let held = match setup {
        GroupSetup::Start => match s
            .group_starting
            .take_if(|start| start.call_instance == call.call_instance)
        {
            Some(start) => Installed {
                offers: HeldOffers::new(),
                claims: start.claims,
                install: call.install,
            },
            None => return refuse(call, START_ENDED.into()),
        },
        GroupSetup::Join { claim_nonce } => match s.group_claiming.take_if(|claim| {
            claim.won.is_some()
                && claim.claim_nonce == *claim_nonce
                && claim.offer.call_instance == call.call_instance
        }) {
            Some(claim) => Installed {
                offers: claim.offer.offers,
                claims: Vec::new(),
                install: call.install,
            },
            None => return refuse(call, JOIN_ENDED.into()),
        },
        GroupSetup::Rejoin => {
            // (What we believe of it now, for the way in: `group_rejoin::begin`.)
            call.rejoin = Some(super::group_rejoin::Rejoin::installed(
                s,
                &call.group_id,
                &call.call_instance,
            ));
            // Back in a call we started and left: its ring's answers are ours to decide
            // again, as they were while we were out (`group_leave`).
            call.answer_arbiters = super::group_leave::take_arbiters(s, &call.call_instance);
            Installed {
                offers: HeldOffers::new(),
                claims: Vec::new(),
                install: call.install,
            }
        }
    };
    // In a call of this group now: nothing of it to join from outside (`group_seen`) — but a
    // ring of ours keeps word of another call of the group that came while it was being
    // started: it moves into that one (`group_redirect`), once installed.
    let told_of_another = matches!(setup, GroupSetup::Start)
        && s.group_seen
            .get(&call.group_id)
            .is_some_and(|seen| seen.call_instance != call.call_instance);
    if !told_of_another {
        super::group_seen::forget(s, &call.group_id);
    }
    s.group_call = Some(call);
    Ok(held)
}

/// Our offers for a call went out, and the call did not come up here — hung up, ended or
/// failed while it was being joined. Every member hears that we are not coming, from here:
/// this is the step that knows the offers are out, so the terminal follows them on every
/// member's mailbox and none of them reads a late offer as us rejoining. (A hang-up while
/// joining does not send it itself, so it is said once.)
pub(crate) fn leave_unjoined(
    client: &Arc<Client>,
    s: &mut Session,
    group_id: &str,
    call_instance: &str,
    ring_id: &str,
    coordinator: &GroupCoordinator,
) {
    super::group_control::send_group_call_terminal_everywhere(
        client,
        s,
        group_id,
        call_instance,
        ring_id,
        coordinator,
        client_core::callstate::CallTerminalReason::DeclinedHere,
    );
}

/// Start every pair leg a joined call holds a ticket for — the offers that arrived while it
/// rang, was claimed and was being joined. Spawned: each re-locks the session, and decides
/// on its own whose room the pair uses (the owner's: `establish_group_leg`).
pub(crate) fn join_held_offers(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    call_instance: &str,
    held: HeldOffers,
) {
    for (peer_key, (username, call_id, key_b64)) in held {
        eng().spawn(establish_group_leg(
            inner.clone(),
            client.clone(),
            call_instance.to_string(),
            peer_key,
            username,
            Some((call_id, key_b64)),
        ));
    }
}

/// The coordinator named this device: its claim is marked won — holding, from now, the
/// call's microphone mute — and the registry moves to `Winner`. Returns the ring's handle;
/// `None` when no claim of ours is waiting for that winner (a repeat, or a claim already
/// ended), which changes nothing.
pub(crate) fn mark_won(
    s: &mut Session,
    group_id: &str,
    call_instance: &str,
    ring_id: &str,
    claim_nonce: &str,
    device_id: &str,
) -> Option<String> {
    let pending = s.group_claiming.as_mut().filter(|pending| {
        pending.won.is_none()
            && pending.offer.group_id == group_id
            && pending.offer.call_instance == call_instance
            && pending.offer.ring_id == ring_id
            && pending.claim_nonce == claim_nonce
            && pending.answering_device_id == device_id
    })?;
    pending.won = Some(Mute::new(Arc::new(AtomicBool::new(false))));
    let ring_handle = pending.offer.ring_handle.clone();
    let _ = s.calls().registry.transition(
        call_instance,
        ring_id,
        client_core::callstate::CallPhase::Winner,
        now_secs(),
    );
    Some(ring_handle)
}

/// End a claim the coordinator never answered, at the claim's deadline: the ring is over
/// and the page is told. A claim that won is a call being joined, and not this timer's to
/// end — it used to be safe only because a won claim left the session at once.
pub(crate) fn spawn_claim_timeout(
    inner: &Arc<Mutex<Session>>,
    call_instance: String,
    claim_nonce: String,
    expires_at: u64,
) {
    let inner = inner.clone();
    eng().spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(
            expires_at.saturating_sub(now_secs()),
        ))
        .await;
        let mut s = inner.lock().await;
        if let Some(pending) = s.group_claiming.take_if(|pending| {
            pending.won.is_none()
                && pending.claim_nonce == claim_nonce
                && pending.offer.call_instance == call_instance
        }) {
            let _ = record_call_terminal(
                &mut s,
                &pending.offer.call_instance,
                &pending.offer.ring_id,
                client_core::callstate::CallTerminalReason::Expired,
            );
            super::group_seen::ring_over(&mut s, &pending.offer, false);
            log_group_call_event(&mut s, &pending.offer.group_id, "📞 Group call ended");
            eng().emit("group_call", serde_json::json!({ "kind": "ended" }));
        }
    });
}

/// How long a join's warm-up (every member's verified roster, our own) may take. A won
/// claim makes the account busy and holds the system call, so it may not hang there for
/// as long as the network likes; past this the join has failed (see `finish_group_call_accept`).
pub(crate) const JOIN_WARM_UP_GIVEUP: std::time::Duration = std::time::Duration::from_secs(15);

/// Tell the coordinator of `claim`'s call that this device is not coming — while only the
/// coordinator knows of the answer (no offers of ours out yet: `PendingGroupClaim::offers_out`).
/// It named this device winner, or is about to, and would wait for it until the signal
/// lifetime runs out.
pub(crate) fn tell_coordinator(
    client: &Arc<Client>,
    s: &mut Session,
    claim: &PendingGroupClaim,
    reason: client_core::callstate::CallTerminalReason,
) {
    if claim.offers_out || !is_current(s, client) {
        return;
    }
    let offer = &claim.offer;
    super::group_control::send_group_call_terminal_to(
        client,
        s,
        &offer.group_id,
        &offer.call_instance,
        &offer.ring_id,
        &offer.coordinator,
        reason,
        Some(&offer.coordinator.username),
    );
}

/// The join of a won claim failed (no roster in time, no relay, no audio): end it here — the
/// terminal written, the system call the ring created down, the page told — and tell whoever
/// knows of it: the coordinator if our offers were not out, every member (already, from
/// `finish_group_call_accept`) if they were. `false` when the claim is gone: something else
/// ended the call while it was being joined, and dealt with all of that.
pub(crate) fn join_failed(
    client: &Arc<Client>,
    s: &mut Session,
    call_instance: &str,
    claim_nonce: &str,
) -> bool {
    let Some(claim) = s.group_claiming.take_if(|claim| {
        claim.won.is_some()
            && claim.claim_nonce == claim_nonce
            && claim.offer.call_instance == call_instance
    }) else {
        return false;
    };
    let reason = client_core::callstate::CallTerminalReason::TransportError;
    tell_coordinator(client, s, &claim, reason);
    let _ = record_call_terminal(s, call_instance, &claim.offer.ring_id, reason);
    super::group_seen::ring_over(s, &claim.offer, false);
    eng().end_system_call(&claim.offer.ring_handle, telecom::cause::ERROR);
    eng().emit("group_call", serde_json::json!({ "kind": "ended" }));
    true
}
