use crate::*;

use super::auth::verified_sender_device;
use super::group_control::send_group_call_winner_everywhere;

pub(super) async fn handle_group_answer_signal(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    event: InboundEvent,
) {
    match event {
        InboundEvent::GroupCallAnswerClaimedV2 {
            sender_identity_key,
            group_id,
            call_instance_id,
            ring_id,
            claim_nonce,
            answering_device_id,
            reply_to_mailbox,
            expires_at,
        } => {
            let mut s = inner.lock().await;
            if !client_core::callstate::valid_call_id(&call_instance_id)
                || !client_core::callstate::valid_call_id(&ring_id)
                || !client_core::callstate::valid_control_expiry(expires_at, now_secs())
            {
                return;
            }
            let Some(group) = s.history.group(&group_id).cloned() else {
                return;
            };
            let sender_account = s.history.attribute_device(&sender_identity_key);
            let Some(member) = group.members.iter().find(|member| {
                member.identity_key == sender_account || member.identity_key == sender_identity_key
            }) else {
                return;
            };
            let Some(ring_matches) = s
                .group_call
                .as_ref()
                .filter(|call| {
                    call.group_id == group_id
                        && call.call_instance == call_instance_id
                        && call.ring_id == ring_id
                        && call.deadline.ring_expires_at >= now_secs()
                })
                .map(|call| {
                    call.coordinator.identity_key
                        == s.account
                            .as_ref()
                            .map(|account| account.ratchet_ref().identity_key())
                            .unwrap_or_default()
                        && call.coordinator.device_id == s.history.self_device_id()
                })
                // A call we started and left while others were in it, still ringing: a
                // member answers the call that runs without us, and we still name winners
                // (`group_leave`).
                .or_else(|| {
                    super::group_leave::arbitrating(&mut s, &group_id, &call_instance_id, &ring_id)
                        .then_some(true)
                })
            else {
                // The call this claim answers may be one we are still starting: its offers
                // are out, its arbiters not yet. Held for it, to be handled from the top
                // once it is up (`group_start`).
                let held = super::group_start::hold_early_claim(
                    &mut s,
                    InboundEvent::GroupCallAnswerClaimedV2 {
                        sender_identity_key,
                        group_id,
                        call_instance_id,
                        ring_id,
                        claim_nonce,
                        answering_device_id,
                        reply_to_mailbox,
                        expires_at,
                    },
                );
                if held {
                    crate::diag!("[call] group answer claim held: our call is still starting");
                }
                return;
            };
            if !ring_matches
                || !verified_sender_device(
                    &s.history,
                    &member.username,
                    &sender_identity_key,
                    &answering_device_id,
                )
                || client
                    .device_mailbox(&member.username, &answering_device_id)
                    .ok()
                    .as_deref()
                    != Some(reply_to_mailbox.as_str())
            {
                return;
            }
            let claim = client_core::callstate::AnswerClaim {
                call_instance_id: call_instance_id.clone(),
                offer_id: ring_id.clone(),
                claim_nonce,
                answering_device_id,
                reply_to_mailbox,
            };
            let decision = {
                let in_call = s.group_call.as_ref().is_some_and(|call| {
                    call.group_id == group_id
                        && call.call_instance == call_instance_id
                        && call.ring_id == ring_id
                });
                let arbiters = if in_call {
                    &mut s
                        .group_call
                        .as_mut()
                        .expect("checked above")
                        .answer_arbiters
                } else {
                    let Some(arbiters) = super::group_leave::arbiters(
                        &mut s,
                        &group_id,
                        &call_instance_id,
                        &ring_id,
                    ) else {
                        return;
                    };
                    arbiters
                };
                arbiters
                    .entry(sender_account)
                    .or_insert_with(|| {
                        client_core::callstate::AnswerArbiter::new(
                            call_instance_id.clone(),
                            ring_id.clone(),
                        )
                    })
                    .claim(&claim)
            };
            let winner = match decision {
                client_core::callstate::ClaimDecision::Winner(ref winner)
                | client_core::callstate::ClaimDecision::Duplicate(ref winner)
                | client_core::callstate::ClaimDecision::Lost(ref winner) => winner.clone(),
                client_core::callstate::ClaimDecision::Invalid => return,
            };
            // The word goes back to the device that claimed — sealed to its key, on its own
            // mailbox — whichever device won; the account's other devices get it by the fan.
            // (Paired with the winner's mailbox instead, the copy for a device that lost was
            // posted where the winner reads, which cannot open it: "could not be decrypted"
            // at the winner of every same-moment answer by two devices of one account.)
            let _ = send_group_call_winner_everywhere(
                client,
                &mut s,
                &member.username,
                &sender_identity_key,
                &claim.reply_to_mailbox,
                &group_id,
                &call_instance_id,
                &ring_id,
                &winner.claim_nonce,
                &winner.answering_device_id,
            );
        }
        InboundEvent::GroupCallWinnerV2 {
            sender_identity_key,
            group_id,
            call_instance_id,
            ring_id,
            claim_nonce,
            winner_device_id,
            expires_at,
        } => {
            let mut s = inner.lock().await;
            if !client_core::callstate::valid_call_id(&call_instance_id)
                || !client_core::callstate::valid_call_id(&ring_id)
                || !client_core::callstate::valid_control_expiry(expires_at, now_secs())
            {
                return;
            }
            let my_device_id = s.history.self_device_id();
            let origin = s
                .group_claiming
                .as_ref()
                // A claim that already won is a call being joined: a repeated winner (they
                // are delivered at least once) changes nothing.
                .filter(|pending| pending.won.is_none())
                .map(|pending| &pending.offer)
                .or(s.group_incoming.as_ref())
                .filter(|offer| {
                    offer.group_id == group_id
                        && offer.call_instance == call_instance_id
                        && offer.ring_id == ring_id
                        && offer.coordinator.identity_key == sender_identity_key
                        && offer.deadline.expires_at >= now_secs()
                });
            let Some(origin) = origin else {
                return;
            };
            if !verified_sender_device(
                &s.history,
                &origin.coordinator.username,
                &sender_identity_key,
                &origin.coordinator.device_id,
            ) {
                return;
            }
            if winner_device_id == my_device_id {
                // Won. Announcing ourselves to the mesh is roster + relay + audio work, with
                // the lock released, and the claim stays where it is for all of it — marked
                // won, holding the call's mute — until `spawn_group_call` installs the call by
                // taking it (`group_join`). Meanwhile it is the account's call: another
                // member's offer is collected for it instead of ringing again, and a hang-up,
                // Telecom's End, a hold, the vault locking or the coordinator ending the call
                // all find it, as they find a claim still waiting.
                if super::group_join::mark_won(
                    &mut s,
                    &group_id,
                    &call_instance_id,
                    &ring_id,
                    &claim_nonce,
                    &winner_device_id,
                )
                .is_none()
                {
                    return;
                }
                drop(s);
                if finish_group_call_accept(inner, client, &call_instance_id, &claim_nonce)
                    .await
                    .is_err()
                {
                    // Ours to end unless something else already ended it (and dealt with
                    // the system call and the page there).
                    super::group_join::join_failed(
                        client,
                        &mut *inner.lock().await,
                        &call_instance_id,
                        &claim_nonce,
                    );
                    return;
                }
                eng().emit("group_call", serde_json::json!({ "kind": "accepted" }));
            } else {
                let mut cancelled_ring = None;
                if let Some(offer) = s.group_incoming.take_if(|offer| {
                    offer.group_id == group_id
                        && offer.call_instance == call_instance_id
                        && offer.ring_id == ring_id
                }) {
                    // In the call on another of our devices: joinable from here too.
                    super::group_seen::ring_over(&mut s, &offer, true);
                    cancelled_ring = Some(offer.ring_handle);
                }
                // We answered and another of our devices won: the ring notification went
                // with `accept_ring`, but the system call is ours to take down.
                if let Some(pending) = s.group_claiming.take_if(|pending| {
                    pending.won.is_none()
                        && pending.offer.group_id == group_id
                        && pending.offer.call_instance == call_instance_id
                        && pending.offer.ring_id == ring_id
                }) {
                    eng().end_system_call(
                        &pending.offer.ring_handle,
                        telecom::cause::ANSWERED_ELSEWHERE,
                    );
                    super::group_seen::ring_over(&mut s, &pending.offer, true);
                }
                let _ = record_call_terminal(
                    &mut s,
                    &call_instance_id,
                    &ring_id,
                    client_core::callstate::CallTerminalReason::AnsweredElsewhere,
                );
                if let Some(ring_handle) = cancelled_ring {
                    eng().cancel_ring(&ring_handle, "");
                }
                eng().emit(
                    "group_call",
                    handled_event(client_core::callstate::CallTerminalReason::AnsweredElsewhere),
                );
            }
        }
        InboundEvent::GroupCallTerminalV2 {
            sender_identity_key,
            group_id,
            call_instance_id: call_instance,
            ring_id,
            reason,
            actor_device_id,
            coordinator_username,
            coordinator_identity_key,
            coordinator_device_id,
            expires_at,
        } => {
            let mut s = inner.lock().await;
            let Some(sender_username) =
                super::auth::member_username(&s.history, &sender_identity_key)
            else {
                return;
            };
            let Some(group) = s.history.group(&group_id) else {
                return;
            };
            let sender_account = s.history.attribute_device(&sender_identity_key);
            let coordinator_account = s.history.attribute_device(&coordinator_identity_key);
            let is_member = group.members.iter().any(|member| {
                member.identity_key == sender_account || member.identity_key == sender_identity_key
            });
            let coordinator_is_member = group.members.iter().any(|member| {
                member.username == coordinator_username
                    && (member.identity_key == coordinator_account
                        || member.identity_key == coordinator_identity_key)
            });
            if !client_core::callstate::valid_call_id(&call_instance)
                || !client_core::callstate::valid_call_id(&ring_id)
                || !client_core::callstate::valid_control_expiry(expires_at, now_secs())
                || !is_member
                || !coordinator_is_member
                || !verified_sender_device(
                    &s.history,
                    &sender_username,
                    &sender_identity_key,
                    &actor_device_id,
                )
                || !verified_sender_device(
                    &s.history,
                    &coordinator_username,
                    &coordinator_identity_key,
                    &coordinator_device_id,
                )
            {
                return;
            }
            let coordinator_terminal = sender_identity_key == coordinator_identity_key
                && actor_device_id == coordinator_device_id
                && matches!(
                    reason,
                    client_core::callstate::CallTerminalReason::CallerCancelled
                        | client_core::callstate::CallTerminalReason::Expired
                        | client_core::callstate::CallTerminalReason::TransportError
                );
            if coordinator_terminal
                && matches!(
                    record_call_terminal(&mut s, &call_instance, &ring_id, reason),
                    client_core::callstate::TerminalDecision::Conflict
                        | client_core::callstate::TerminalDecision::Invalid
                        | client_core::callstate::TerminalDecision::Capacity
                )
            {
                return;
            }
            // What we know of calls we are not in (`group_seen`): the coordinator's terminal
            // ends this one for everyone; a member's takes them out of it. (From 0.1.70 the
            // starter sends the coordinator's terminal only while nobody else is in the call;
            // leaving one that runs, it sends a member's leave — `group_leave`. A v0.1.69
            // starter's hang-up is still honoured as the end: its v0.1.69 members all end.)
            if coordinator_terminal {
                super::group_seen::over(&mut s, &call_instance);
            } else if s
                .group_call
                .as_ref()
                .is_none_or(|call| call.call_instance != call_instance)
            {
                super::group_seen::terminal_seen(
                    &mut s,
                    &group_id,
                    &call_instance,
                    &sender_identity_key,
                    &sender_username,
                    reason == client_core::callstate::CallTerminalReason::Busy,
                );
                // A ring we started and left: a winner not coming frees its account's answer.
                super::group_leave::withdrawn(
                    &mut s,
                    &call_instance,
                    &ring_id,
                    &sender_account,
                    &actor_device_id,
                );
            }
            if coordinator_terminal {
                if let Some(call) = s.group_call.take_if(|call| {
                    call.call_instance == call_instance
                        && call.ring_id == ring_id
                        && call.group_id == group_id
                        && call.coordinator.identity_key == coordinator_identity_key
                        && call.coordinator.device_id == coordinator_device_id
                }) {
                    super::group_end::log_group_end(
                        &call,
                        &format!("the coordinator ended it ({reason:?})"),
                    );
                    let _ = call.stop.send(true);
                    call.media.end_capture(); // before the platform hears it is over
                    eng().end_system_call(&call.ring_handle, disconnect_cause(reason));
                    log_group_call_end(&mut s, &call.group_id, false, &call.clock);
                    eng().emit("group_call", serde_json::json!({ "kind": "ended" }));
                    return;
                }
            }
            if let Some(call) = s.group_call.as_mut().filter(|call| {
                call.call_instance == call_instance
                    && call.ring_id == ring_id
                    && call.group_id == group_id
                    && call.coordinator.identity_key == coordinator_identity_key
                    && call.coordinator.device_id == coordinator_device_id
            }) {
                call.legs_added.remove(&sender_identity_key);
                // Left: no room of theirs is kept to rejoin (`group_legs`).
                call.held_reoffers.remove(&sender_identity_key);
                // Nor are they still joining, if it is the device that won their answer
                // (or none did): the no-answer timeout stops waiting for an answer that is
                // not coming. Another of their devices declining does not end the winner's
                // join.
                if !call
                    .connected
                    .lock()
                    .unwrap()
                    .contains_key(&sender_identity_key)
                    && call
                        .answer_arbiters
                        .get(&sender_account)
                        .is_some_and(|arbiter| {
                            arbiter
                                .winner()
                                .is_none_or(|winner| winner.answering_device_id == actor_device_id)
                        })
                {
                    call.answer_arbiters.remove(&sender_account);
                }
                // Another device of theirs is heard in the call (on an older version, which
                // does not hand a call over): this device's leave is not the member's.
                let still_in = super::group_recover::sibling_heard(
                    call,
                    &sender_identity_key,
                    &sender_username,
                );
                if !sender_username.is_empty() && !still_in {
                    call.departed.insert(sender_username.clone());
                }
                // That device's own leave: it is neither brought back nor kept out — a word of
                // it later is a deliberate return (`group_takeover`).
                if still_in {
                    call.takeover.left.insert(sender_identity_key.clone());
                    call.takeover.moved.remove(&sender_identity_key);
                    if let Some(recovery) = call.recovering.get(&sender_identity_key) {
                        recovery.supersede();
                    }
                }
                // A member who left gives its stream ids back (a dropped leg keeps them), and
                // the page hears their streams ended — and that a drop was a leave.
                super::group_pump::member_left(
                    call,
                    &sender_identity_key,
                    &sender_username,
                    still_in,
                );
                if !still_in
                    && !call
                        .connected
                        .lock()
                        .unwrap()
                        .contains_key(&sender_identity_key)
                {
                    eng().emit(
                        "group_call",
                        serde_json::json!({
                            "kind": "peer_declined",
                            "username": sender_username,
                            // In another call (perhaps the group's own: `group_redirect`).
                            "busy": reason == client_core::callstate::CallTerminalReason::Busy,
                        }),
                    );
                }
            } else if coordinator_terminal {
                if let Some(pending) = s.group_incoming.take_if(|pending| {
                    pending.call_instance == call_instance
                        && pending.ring_id == ring_id
                        && pending.group_id == group_id
                        && pending.coordinator.identity_key == coordinator_identity_key
                        && pending.coordinator.device_id == coordinator_device_id
                }) {
                    let name = ring_title(&s, &pending.group_name);
                    eng().cancel_ring(&pending.ring_handle, &name);
                    log_group_call_event(
                        &mut s,
                        &pending.group_id,
                        &format!("📞 Missed group call from {}", pending.rang_by_username),
                    );
                    eng().emit("group_call", serde_json::json!({ "kind": "missed" }));
                } else if let Some(pending) = s.group_claiming.take_if(|pending| {
                    pending.offer.call_instance == call_instance
                        && pending.offer.ring_id == ring_id
                        && pending.offer.group_id == group_id
                        && pending.offer.coordinator.identity_key == coordinator_identity_key
                        && pending.offer.coordinator.device_id == coordinator_device_id
                }) {
                    eng().end_system_call(&pending.offer.ring_handle, disconnect_cause(reason));
                    log_group_call_event(&mut s, &pending.offer.group_id, "📞 Group call ended");
                    eng().emit("group_call", handled_event(reason));
                }
            } else if let Some(pending) = s.group_incoming.as_mut().filter(|pending| {
                pending.call_instance == call_instance
                    && pending.ring_id == ring_id
                    && pending.group_id == group_id
            }) {
                // The last one we knew in the call left: nobody to join (`group_nobody`).
                if pending.offers.remove(&sender_identity_key).is_some()
                    && pending.offers.is_empty()
                {
                    super::group_nobody::arm(inner, client, &call_instance, &ring_id);
                }
            } else if let Some(pending) = s.group_claiming.as_mut().filter(|pending| {
                pending.offer.call_instance == call_instance
                    && pending.offer.ring_id == ring_id
                    && pending.offer.group_id == group_id
            }) {
                if pending.offer.offers.remove(&sender_identity_key).is_some()
                    && pending.offer.offers.is_empty()
                    && pending.won.is_none()
                {
                    super::group_nobody::arm(inner, client, &call_instance, &ring_id);
                }
            }
        }
        _ => {}
    }
}
