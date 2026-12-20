//! Attribution self-heal: inbound content from a device key we cannot attribute,
//! whose claimed username is a pinned contact or known group member, is quarantined
//! (`Session::pending_attr`) instead of silently dropped by the request gate's spoof
//! rule, then replayed after a KT-verified roster re-resolve. Split from runtime.rs; the delivery
//! loop quarantines through [`quarantine`] and spawns [`resolve_attr_and_replay`], and
//! `accept_key_change` drains the same quarantine after re-pinning a rotated key.

use crate::*;

/// Attribution-quarantine cap per claimed username (see `Session::pending_attr`).
pub(crate) const PENDING_ATTR_CAP: usize = 64;

/// Quarantine `event` if it comes from a device key nothing attributes while claiming a
/// name we know (`History::device_resolution_candidate`): it may be a device the account
/// linked, its key rotated, or — for an account that never linked one — its KT binding we
/// have not resolved yet. `None`: not quarantined, handle it normally. `Some(resolve)`:
/// held; `resolve` names the account to re-resolve when none is in flight for it yet.
pub(crate) fn quarantine(s: &mut Session, event: &InboundEvent) -> Option<Option<String>> {
    let username =
        event
            .attribution_claim()
            .and_then(|(sender_identity_key, sender_username)| {
                s.history
                    .device_resolution_candidate(sender_identity_key, sender_username)
            })?;
    let held = s.pending_attr.entry(username.clone()).or_default();
    if held.len() < PENDING_ATTR_CAP {
        held.push(event.clone());
    }
    Some(s.attr_inflight.insert(username.clone()).then_some(username))
}

/// Re-resolve `username`'s roster (KT-verified) and replay their quarantined events.
/// On success each event goes through the exact normal inbound treatment (apply →
/// visibility-gated notification → UI nudge). A device still absent from the verified
/// roster after the refresh is a real spoof: its events are dropped, loudly. A network
/// failure re-queues everything — the next message from that sender (or an
/// `accept_key_change`) retries.
pub(crate) async fn resolve_attr_and_replay(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    username: &str,
) {
    let replay = {
        let mut s = inner.lock().await;
        s.attr_inflight.remove(username);
        let events = s.pending_attr.remove(username).unwrap_or_default();
        if events.is_empty() {
            return;
        }
        // Still across the network call (bounded by the client's request timeouts); the
        // commands a page runs by itself no longer do this (`cmd::off_lock`).
        let resolved = match client
            .resolve_account_devices(&mut s.history, username)
            .await
        {
            Ok(resolved) => resolved,
            Err(_) => {
                crate::diag!(
                    "client: roster re-resolve for {username} failed; {} event(s) stay quarantined",
                    events.len()
                );
                s.pending_attr.insert(username.to_string(), events);
                return;
            }
        };
        let replay = replay_resolved(&mut s, username, events, &resolved);
        let _ = s.persist();
        replay
    };
    finish_replay(inner, client, replay).await;
}

/// What a replay leaves to do once the session is released.
pub(crate) struct Replay {
    plans: Vec<NotifPlan>,
    call_signals: Vec<InboundEvent>,
    applied: bool,
}

/// Replay `username`'s quarantined `events` after a KT-verified resolve found `resolved`
/// (and `Client::resolve_account_devices` settled the local pin from it). An event whose
/// sender key is one of the verified devices of the name it claims goes on — a call
/// signal to the call handlers (which apply their own membership checks), content through
/// `History::apply` (whose request gate treats a stranger as a stranger). A key the
/// resolve did not verify, still unattributed, is a spoof: dropped.
pub(crate) fn replay_resolved(
    s: &mut Session,
    username: &str,
    events: Vec<InboundEvent>,
    resolved: &client_core::multidevice::ResolvedDevices,
) -> Replay {
    let mut replay = Replay {
        plans: Vec::new(),
        call_signals: Vec::new(),
        applied: false,
    };
    let me = s
        .account
        .as_ref()
        .map(|a| a.account_id().to_string())
        .unwrap_or_default();
    let level = s.prefs.notif_level.clone();
    for event in &events {
        let key = event.sender_identity_key().to_string();
        let claimed = event
            .attribution_claim()
            .map(|(_, username)| username)
            .unwrap_or_default();
        let verified =
            claimed == username && resolved.devices.iter().any(|d| d.identity_key == key);
        if !verified
            && s.history
                .device_resolution_candidate(&key, claimed)
                .is_some()
        {
            crate::diag!(
                "client: dropping quarantined event from {key}: not in {username}'s verified roster"
            );
            continue;
        }
        if s.history.peer_blocked(&key) {
            continue;
        }
        if event.is_call_signal() {
            replay.call_signals.push(event.clone());
            continue;
        }
        s.history.apply(event);
        replay.applied = true;
        let convo = s.history.attribute_device(&key);
        let plan = if s.history.request_pending_for_key(&convo) {
            s.history
                .request_needs_notify(&convo)
                .then(|| request_notif_plan(&s.history, &convo, &level))
        } else {
            let visible = match event {
                InboundEvent::Message { msg_id, .. } | InboundEvent::Attachment { msg_id, .. } => {
                    s.history.message(&convo, msg_id).is_some()
                }
                _ => true,
            };
            visible
                .then(|| notif_for_event(&s.history, event, &level, &me))
                .flatten()
        };
        replay.plans.extend(plan);
    }
    replay
}

/// The rest of a replay, the session released: the page told, notifications posted, call
/// signals handled.
pub(crate) async fn finish_replay(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    replay: Replay,
) {
    if replay.applied {
        eng().emit("sync", ());
    }
    for plan in &replay.plans {
        notify_now(plan);
    }
    for event in replay.call_signals {
        handle_call_signal(inner, client, event).await;
    }
}
