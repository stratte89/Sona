use super::auth::{
    valid_offer_shape, verified_group_coordinator, verified_group_member, verified_sender_device,
};
use crate::*;
use client_core::groupshare::{local_group_caps, supports_group_share};

/// This device advertises `gshare1` (group sharing is on here).
fn we_can_share() -> bool {
    supports_group_share(&local_group_caps())
}

/// Whether an offer from `key` for the call in progress — stamped `created_at` by its
/// sender, naming room `call_id` — is that device's newest word on itself, to learn its caps
/// from. Not when an offer it stamped later has been learnt from already: a delayed copy of
/// an old one (an owner's re-offer of a room the pair has since moved on from, which
/// `group_legs::owners_room` refuses as older) would otherwise put back what the device said
/// before. Nor when its room was used here already (a replay). Equal stamps: this one, the
/// later delivery. A member who leaves starts afresh (`group_pump::member_left`).
pub(crate) fn caps_fresh(gc: &mut GroupCallCtl, key: &str, call_id: &str, created_at: u64) -> bool {
    if gc.used_call_ids.contains(call_id) {
        return false;
    }
    let newest = gc.caps_seen.entry(key.to_string()).or_insert(0);
    if created_at < *newest {
        return false;
    }
    *newest = created_at;
    true
}

/// An inbound group-call OFFER: the ring itself, and every later member's leg for a call
/// already accepted. Split out of `signal.rs` (size ratchet) — the answer-side group
/// controls live in `group_signal.rs`, and everything here is the offer path.
pub(crate) async fn handle_group_call_offer(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    event: InboundEvent,
) {
    match event {
        InboundEvent::GroupCallOfferedV2 {
            sender_identity_key,
            sender_username,
            group_id,
            call_instance_id: call_instance,
            ring_id,
            offer_id,
            call_id,
            key_b64,
            created_at,
            ring_expires_at,
            expires_at,
            caller_device_id,
            coordinator_username,
            coordinator_identity_key,
            coordinator_device_id,
            coordinator_reply_to_mailbox,
            resume,
            caps,
        } => {
            let mut s = inner.lock().await;
            if !valid_offer_shape(
                &[&call_instance, &ring_id, &offer_id],
                &call_id,
                &key_b64,
                created_at,
                ring_expires_at,
                expires_at,
                now_secs(),
            ) || !verified_sender_device(
                &s.history,
                &sender_username,
                &sender_identity_key,
                &caller_device_id,
            ) {
                return;
            }
            let Some(group) = s.history.group(&group_id).cloned() else {
                return;
            };
            if !verified_group_member(&s.history, &group, &sender_identity_key) {
                return;
            }
            let coordinator_ok = verified_group_coordinator(
                client,
                &s.history,
                &group,
                &coordinator_username,
                &coordinator_identity_key,
                &coordinator_device_id,
                &coordinator_reply_to_mailbox,
            );
            if !coordinator_ok
                || (sender_identity_key == coordinator_identity_key
                    && (caller_device_id != coordinator_device_id
                        || sender_username != coordinator_username))
            {
                return;
            }
            let active_match = s.group_call.as_ref().is_some_and(|call| {
                call.call_instance == call_instance
                    && call.ring_id == ring_id
                    && call.coordinator.identity_key == coordinator_identity_key
                    && call.coordinator.device_id == coordinator_device_id
            });
            // A `resume` offer never rings. For a call we are not in, it still says its
            // sender is in that call (a member coming back, a pair's owner bringing back a
            // pair our restart dropped): the call button joins it (`group_seen`).
            if resume && !active_match {
                let username = offer_username(&s, &sender_username, &sender_identity_key);
                super::group_seen::offer_seen(
                    &mut s,
                    super::group_seen::OfferSeen {
                        group_id: &group_id,
                        call_instance: &call_instance,
                        ring_id: &ring_id,
                        coordinator: GroupCoordinator {
                            username: coordinator_username,
                            identity_key: coordinator_identity_key,
                            device_id: coordinator_device_id,
                            reply_to_mailbox: coordinator_reply_to_mailbox,
                        },
                        sender_key: &sender_identity_key,
                        username,
                        ticket: (&call_id, &key_b64),
                        created_at,
                        expires_at,
                        caps: &caps,
                        deadline: None,
                    },
                );
                // A ring of ours for this group, nobody in it yet, moves into that call.
                super::group_redirect::follow_if_ringing(inner, client, &s, &group_id);
                return;
            }
            // A group ring's registry record is keyed by `ring_id`, and so is the capsule
            // that may have announced it first — take that presentation over, exactly as
            // the 1:1 path does, or a locked phone that already showed the generic ring
            // gets a second one when the encrypted offer lands.
            let mut adopted = None;
            let retention = call_retention_secs(&s); // before `s.calls()` borrows mutably
            if !resume && !active_match {
                match s.calls().registry.receive_offer(
                    &call_instance,
                    &ring_id,
                    created_at,
                    ring_expires_at,
                    now_secs(),
                    retention,
                ) {
                    client_core::callstate::OfferDecision::Ring => {
                        adopted = adopt_capsule_ring(&mut s, &call_instance, &ring_id);
                    }
                    client_core::callstate::OfferDecision::Duplicate => {
                        adopted = adopt_capsule_ring(&mut s, &call_instance, &ring_id);
                        // A capsule made this a "duplicate": it is not one — this is the
                        // layer carrying the media capability, so it owns the ring now.
                        // Without a capsule to adopt, a real duplicate offer from a second
                        // member is still expected here (each member offers its own leg).
                    }
                    // Our ring of this call is over (we declined it, missed it, left the
                    // call): it does not ring again — and its sender, joining late, is in
                    // it (`group_seen`).
                    client_core::callstate::OfferDecision::Suppressed(_) => {
                        let username = offer_username(&s, &sender_username, &sender_identity_key);
                        super::group_seen::offer_seen(
                            &mut s,
                            super::group_seen::OfferSeen {
                                group_id: &group_id,
                                call_instance: &call_instance,
                                ring_id: &ring_id,
                                coordinator: GroupCoordinator {
                                    username: coordinator_username,
                                    identity_key: coordinator_identity_key,
                                    device_id: coordinator_device_id,
                                    reply_to_mailbox: coordinator_reply_to_mailbox,
                                },
                                sender_key: &sender_identity_key,
                                username,
                                ticket: (&call_id, &key_b64),
                                created_at,
                                expires_at,
                                caps: &caps,
                                deadline: Some(GroupRingDeadline {
                                    created_at,
                                    ring_expires_at,
                                    expires_at,
                                }),
                            },
                        );
                        super::group_redirect::follow_if_ringing(inner, client, &s, &group_id);
                        return;
                    }
                    client_core::callstate::OfferDecision::Expired
                    | client_core::callstate::OfferDecision::Invalid
                    | client_core::callstate::OfferDecision::Capacity => return,
                }
            }
            let username = if sender_username.is_empty() {
                super::auth::member_username(&s.history, &sender_identity_key)
                    .unwrap_or_else(|| sender_identity_key.chars().take(8).collect())
            } else {
                sender_username
            };

            // Already in this call: the offer is presence + ticket — start the leg.
            // A fresh offer also un-marks a departed member (they are rejoining); and a
            // member's, to the pair's owner, gives the owner's offers of the way back their
            // budget again (`group_recover`). Not the owner's to the member: the member's
            // own asks are spent only on the pair being heard, or two ends whose voice never
            // meets would wake each other for as long as the call lasts.
            if let Some(gc) = s.group_call.as_mut().filter(|g| {
                g.call_instance == call_instance
                    && g.ring_id == ring_id
                    && g.coordinator.identity_key == coordinator_identity_key
                    && g.coordinator.device_id == coordinator_device_id
                    // (A call we came back to may not know its ring's deadlines.)
                    && (resume
                        || g.rejoin.is_some()
                        || (g.deadline.created_at == created_at
                            && g.deadline.ring_expires_at == ring_expires_at
                            && g.deadline.expires_at == expires_at))
            }) {
                // A device of theirs the call moved away from, back on its own (an old device
                // after a long outage): not taken back in while the other one is heard.
                if super::group_recover::replaced(gc, &sender_identity_key, &username) {
                    crate::diag!("[group] {username}: an old device of theirs is back; the call is on another: not taken in");
                    return;
                }
                // A device that left beside another of its member's is back.
                gc.takeover.left.remove(&sender_identity_key);
                let was_departed = gc.departed.remove(&username);
                // A member's word since we came back: the call runs (`group_rejoin`).
                if let Some(rejoin) = gc.rejoin.as_mut() {
                    rejoin.evidence = true;
                }
                // Before the leg, owner or not: what a device says about itself holds
                // whichever side of glare its ticket falls on — a re-offer of a dropped pair
                // included (`client_core::groupshare::PeerCaps`) — unless it is not its
                // newest word.
                let fresh = caps_fresh(gc, &sender_identity_key, &call_id, created_at);
                if fresh {
                    gc.peer_caps.learn(&sender_identity_key, &caps);
                }
                let we_own = gc.my_key.as_str() < sender_identity_key.as_str();
                // An owner's `resume` room — a member coming back, or bringing back a pair
                // its restart dropped — gets no offer of ours in return: we take the room.
                // Then it would never learn what we can see, and would send us nothing but
                // voice: we tell it once the pair is heard.
                if fresh && resume && !we_own && supports_group_share(&caps) && we_can_share() {
                    gc.caps_owed.insert(sender_identity_key.clone());
                }
                if we_own {
                    gc.reoffer_attempts.remove(&username);
                    // We own the pair: the offer is presence, the room is ours.
                    eng().spawn(establish_group_leg(
                        inner.clone(),
                        client.clone(),
                        call_instance,
                        sender_identity_key,
                        username,
                        Some((call_id, key_b64)),
                    ));
                } else {
                    // A member coming back into the call (a `resume` offer from one who left,
                    // or whose room we never took): see `ask_back`.
                    let returning = resume
                        && (was_departed || !gc.leg_rooms.contains_key(&sender_identity_key));
                    if let Some((call_id, key_b64)) = super::group_legs::owners_room(
                        gc,
                        &sender_identity_key,
                        &username,
                        (call_id, key_b64),
                        created_at,
                    ) {
                        let ask = returning
                            .then(|| ask_back(gc, &sender_identity_key))
                            .flatten();
                        // Their room, decided here and now, in the order the owner's offers
                        // are delivered and by the owner's own stamp on them — a spawned task
                        // could take two of them the other way round. Only the join waits.
                        eng().spawn(super::group_legs::join_leg(
                            inner.clone(),
                            client.clone(),
                            call_instance.clone(),
                            sender_identity_key.clone(),
                            call_id,
                            key_b64,
                            false,
                        ));
                        if let Some((recovery, after)) = ask {
                            eng().spawn(super::group_recover::run_member_paced(
                                super::group_recover::Pair {
                                    inner: inner.clone(),
                                    client: client.clone(),
                                    call_instance,
                                    install: gc.install,
                                    peer_key: sender_identity_key,
                                    username,
                                },
                                recovery,
                                vec![after],
                            ));
                        }
                    }
                }
                return;
            }
            if resume {
                return;
            }
            // Already ringing for this call: collect the ticket for the accept.
            if let Some(pending) = s.group_incoming.as_mut().filter(|o| {
                o.call_instance == call_instance
                    && o.ring_id == ring_id
                    && o.coordinator.identity_key == coordinator_identity_key
                    && o.coordinator.device_id == coordinator_device_id
                    && o.deadline.created_at == created_at
                    && o.deadline.ring_expires_at == ring_expires_at
                    && o.deadline.expires_at == expires_at
            }) {
                pending.peer_caps.learn(&sender_identity_key, &caps);
                pending
                    .offers
                    .insert(sender_identity_key, (username, call_id, key_b64));
                return;
            }
            // Claimed — or won and being joined (`group_join`): another member who joined at
            // the same moment offers its leg here, and it is held for the call, not rung.
            if let Some(pending) = s.group_claiming.as_mut().filter(|claim| {
                claim.offer.call_instance == call_instance
                    && claim.offer.ring_id == ring_id
                    && claim.offer.coordinator.identity_key == coordinator_identity_key
                    && claim.offer.coordinator.device_id == coordinator_device_id
                    && claim.offer.deadline.created_at == created_at
                    && claim.offer.deadline.ring_expires_at == ring_expires_at
                    && claim.offer.deadline.expires_at == expires_at
            }) {
                pending.offer.peer_caps.learn(&sender_identity_key, &caps);
                pending
                    .offer
                    .offers
                    .insert(sender_identity_key, (username, call_id, key_b64));
                return;
            }
            // Busy with anything else, or the sender is blocked: silent decline for
            // this instance only (mirrors the 1:1 auto-decline).
            if !call_slot_free(&s) || s.history.peer_blocked(&sender_identity_key) {
                let actor_device_id = s.history.self_device_id();
                let control_expires_at =
                    now_secs().saturating_add(client_core::callstate::CALL_SIGNAL_TTL_SECS);
                let envelope = {
                    let sess = &mut *s;
                    let Some(account) = sess.account.as_mut() else {
                        return;
                    };
                    let contact = contact_for(&username, &sender_identity_key);
                    client
                        .prepare_group_call_terminal_v2(
                            account,
                            &contact,
                            &group_id,
                            &call_instance,
                            &ring_id,
                            client_core::callstate::CallTerminalReason::Busy,
                            &actor_device_id,
                            &coordinator_username,
                            &coordinator_identity_key,
                            &coordinator_device_id,
                            control_expires_at,
                        )
                        .ok()
                };
                if let Some(envelope) = envelope {
                    let _ = post_call_controls(client, &mut s, &[envelope]);
                }
                // Busy in a call of the same group: the ringer is shown into it as well.
                super::group_redirect::redirect(
                    inner,
                    client,
                    &mut s,
                    &super::group_redirect::Ring {
                        group_id: &group_id,
                        call_instance: &call_instance,
                        sender_key: &sender_identity_key,
                        sender_device: &caller_device_id,
                        username: &username,
                        coordinator_key: &coordinator_identity_key,
                        coordinator_device: &coordinator_device_id,
                    },
                );
                return;
            }
            // Fresh ring.
            let group_name = group.name.clone();
            let ring_handle = adopted.unwrap_or_else(client_core::callstate::random_call_id);
            let peer_caps = client_core::groupshare::PeerCaps::default();
            peer_caps.learn(&sender_identity_key, &caps);
            s.group_incoming = Some(PendingGroupOffer {
                call_instance: call_instance.clone(),
                ring_id: ring_id.clone(),
                ring_handle: ring_handle.clone(),
                group_id,
                group_name: group_name.clone(),
                rang_by_username: username.clone(),
                coordinator: GroupCoordinator {
                    username: coordinator_username,
                    identity_key: coordinator_identity_key,
                    device_id: coordinator_device_id,
                    reply_to_mailbox: coordinator_reply_to_mailbox,
                },
                deadline: GroupRingDeadline {
                    created_at,
                    ring_expires_at,
                    expires_at,
                },
                offers: std::collections::HashMap::from([(
                    sender_identity_key,
                    (username.clone(), call_id, key_b64),
                )]),
                peer_caps,
            });
            eng().emit(
                "group_call",
                serde_json::json!({ "kind": "incoming", "name": group_name, "from": username }),
            );
            // Native group ring — identical path to 1:1 with the group name as the
            // display name; skipped when the app is on screen (in-app UI rings).
            // Headset-button session starts unconditionally, same as 1:1.
            let ring_name = ring_title(&s, &group_name);
            eng().start_system_call(&ring_handle, &ring_name, false, true);
            if !eng().on_screen() {
                eng().show_ring(&ring_handle, &ring_name, true);
            }
            let inner = inner.clone();
            eng().spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(
                    ring_expires_at.saturating_sub(now_secs()),
                ))
                .await;
                let mut s = inner.lock().await;
                if let Some(o) = s
                    .group_incoming
                    .take_if(|o| o.call_instance == call_instance)
                {
                    eng().cancel_ring(&o.ring_handle, &ring_name);
                    let _ = record_call_terminal(
                        &mut s,
                        &o.call_instance,
                        &o.ring_id,
                        client_core::callstate::CallTerminalReason::Expired,
                    );
                    // Missed, not over: the group's call button joins it (`group_seen`).
                    super::group_seen::ring_over(&mut s, &o, false);
                    log_group_call_event(
                        &mut s,
                        &o.group_id,
                        &format!("📞 Missed group call from {}", o.rang_by_username),
                    );
                    eng().emit("group_call", serde_json::json!({ "kind": "missed" }));
                }
            });
        }
        _ => {}
    }
}

/// The name an offer's sender goes by: the one it claims (checked against its device), else
/// the one its key has in our contacts or groups.
fn offer_username(s: &Session, claimed: &str, key: &str) -> String {
    if claimed.is_empty() {
        super::auth::member_username(&s.history, key).unwrap_or_default()
    } else {
        claimed.to_string()
    }
}

/// The pair with `peer_key` is heard (`group_recover::mark_heard`, under the session lock):
/// if we owe its owner our word on what we can see (`GroupCallCtl::caps_owed`), it goes now
/// — a `resume` offer of a room nobody sits in, as a member's "I am here" is, carrying our
/// caps like every offer. To the owner, with the pair heard, it is presence and caps and
/// nothing more (`establish_group_leg`: nothing to do while they are heard).
///
/// Why it is needed: caps travel only in offers, and in the ring every member offers every
/// other one, so each side of each pair hears from the other. A member coming back
/// (`group_rejoin`), or an owner bringing back a pair its app's restart dropped, offers its
/// rooms, and the members it owns pairs with take them without offering anything back:
/// it never learnt they can see shares, and its share reached only members who happened to
/// offer it something (seen on real app instances). Only with group sharing on at both ends
/// (`caps_owed` is only marked then), so with it off nothing changes on the wire.
pub(crate) fn tell_caps(s: &mut Session, call_instance: &str, peer_key: &str, username: &str) {
    let Some(gc) = s
        .group_call
        .as_mut()
        .filter(|g| g.call_instance == call_instance)
    else {
        return;
    };
    if !gc.caps_owed.remove(peer_key) {
        return;
    }
    let (group_id, ring_id, coordinator, post) = (
        gc.group_id.clone(),
        gc.ring_id.clone(),
        gc.coordinator.clone(),
        gc.recover_cadence.post,
    );
    let Some(client) = s.client.clone().filter(|c| is_current(s, c)) else {
        return;
    };
    // Presence: never a room anyone joins.
    let presence = client_core::call::CallTicket::mint();
    let Some(offers) = super::group_recover::seal_group_offer(
        &client,
        s,
        &group_id,
        call_instance,
        &ring_id,
        &coordinator,
        username,
        &(presence.call_id, presence.key_b64),
    ) else {
        return;
    };
    let _ = s.persist();
    crate::diag!("[group] {username}: told we can see shares (their room, no offer of ours)");
    eng().spawn(async move {
        let _ = tokio::time::timeout(post, client.post_envelopes_concurrent(&offers)).await;
    });
}

/// A member coming back into the call has offered us its room, and we took it. Unless the
/// pair is heard within [`Cadence::rejoin_ask`](super::group_recover::Cadence) we say we are
/// here — it may not be sitting in that room, when it could not tell which of our devices
/// is in the call (`group_rejoin`): our word makes it join its room. Nothing when a recovery
/// of the pair already runs, or for a call that plays a 0.1.69 member.
fn ask_back(
    gc: &mut GroupCallCtl,
    peer_key: &str,
) -> Option<(super::group_recover::Recovery, std::time::Duration)> {
    let after = gc.recover_cadence.rejoin_ask?;
    if gc.connected.lock().unwrap().contains_key(peer_key) {
        return None;
    }
    super::group_recover::register(gc, peer_key).map(|recovery| (recovery, after))
}
