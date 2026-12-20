use super::*;
use std::sync::Arc;

use crate::db::queue::{After, Lost, Op};
use crate::store::Durable;

/// Why a message did or did not earn a push wake (E-10).
///
/// The relay used to make this decision and then forget it instantly: `fire_wake` is
/// fire-and-forget and only a `DeadToken` reaction is visible, by way of a push row
/// disappearing. So "the phone never rang" was unattributable from either end — a device
/// cannot report a wake it never received, and the relay said nothing about having tried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WakeDecision {
    /// A wake is going out to this endpoint.
    Claimed(String),
    /// This class never wakes anyone (receipts, typing, reactions, unrelated self-sync).
    ClassSilent,
    /// A live subscriber already holds this mailbox, so there is nothing to wake.
    SubscriberLive,
    /// The recipient has no push registration at all.
    Unregistered,
    /// Refused by the per-class budget: `wake_debounce_secs`, `call_wake_min_secs`, or the
    /// `CallControl` token bucket.
    Budgeted,
}

impl WakeDecision {
    fn tag(&self) -> &'static str {
        match self {
            WakeDecision::Claimed(_) => "claimed",
            WakeDecision::ClassSilent => "skipped=class-silent",
            WakeDecision::SubscriberLive => "skipped=subscriber-live",
            WakeDecision::Unregistered => "skipped=unregistered",
            WakeDecision::Budgeted => "refused=budget",
        }
    }
}

/// Is wake logging switched on? (`WAKE_LOG=1`)
///
/// **Off by default, and deliberately.** This is a blind relay: it carries ciphertext it
/// cannot read, and its journal must not quietly become a delivery-metadata archive
/// recording who was woken and when. That is exactly the retention `internal/CALL_PLAN.md` §4.5
/// requires honesty about. The operator of a relay debugging their own device can turn it
/// on; nobody's traffic is described without someone choosing it.
///
/// Even switched on it stays content-free: a truncated recipient hash, the wake class, and
/// the decision. Never a payload, a size, or a sender.
pub(crate) fn wake_log_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("WAKE_LOG").is_ok_and(|v| v != "0" && !v.is_empty()))
}

/// Lines per second, so a flood cannot turn the journal into the DoS.
const WAKE_LOG_PER_SEC: u32 = 20;

/// Spend a log slot for this second, reporting how many were suppressed when the second
/// rolls over — a silent cap would be its own dishonesty.
fn wake_log_slot(t: u64) -> Option<u32> {
    use std::sync::Mutex;
    static WINDOW: Mutex<(u64, u32)> = Mutex::new((0, 0));
    let mut w = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    if w.0 != t {
        let suppressed = w.1.saturating_sub(WAKE_LOG_PER_SEC);
        *w = (t, 1);
        return Some(suppressed);
    }
    w.1 = w.1.saturating_add(1);
    (w.1 <= WAKE_LOG_PER_SEC).then_some(0)
}

/// One content-free line per wake decision.
pub(crate) fn log_wake(
    recipient: &IdentityHash,
    class: WakeClass,
    decision: &WakeDecision,
    t: u64,
) {
    if !wake_log_enabled() {
        return;
    }
    let Some(suppressed) = wake_log_slot(t) else {
        return;
    };
    // Boundary-safe (SP-17): a validated hash is ASCII, but the log line must not be the
    // thing that decides whether validation happened upstream — a byte slice at index 8
    // panics on any multibyte input.
    let short: String = recipient.as_str().chars().take(8).collect();
    if suppressed > 0 {
        println!("[wake] {suppressed} line(s) suppressed by the per-second cap");
    }
    println!("[wake] {short} class={class:?} {}", decision.tag());
}

pub(crate) async fn send_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut env): Json<Envelope>,
) -> Response {
    crate::reqlog::entered();
    let Some(key) = client_key(&headers, &state) else {
        return (StatusCode::FORBIDDEN, "no trusted client address").into_response();
    };
    let t = now();
    // Enforce the server-side TTL ceiling before the message is stored anywhere, so both
    // the in-memory queue and the durable DB agree on a bounded expiry (M-3). A client
    // that sends `expires_at: None` gets the default ceiling, not an immortal message.
    env.expires_at = Some(crate::store::clamp_expiry(t, env.expires_at));

    // Under the lock: queue the message in memory, decide the wake, and hand the matching
    // database writes — with the live frames to send once they are committed — to the
    // queue's writer, in the order the memory changed (`db::queue`). The commit itself
    // is waited for after the lock is released: one sender's disk sync no longer holds
    // every other request.
    let wake_class = env.wake;
    let recipient = env.to.clone();
    let msg_id = env.msg_id.clone();
    let (committed, wake, durable) = 'locked: {
        let mut inner = state.lock_inner();
        if let Err(wait) = inner.msg_rate.admit(&key, t) {
            return super::rate_limited(wait);
        }
        // The bytes are what fill memory and disk; the count above is sized for chatting.
        let bytes = crate::store::envelope_bytes(&env) as u64;
        if let Err(wait) = inner.msg_bytes.admit(&key, bytes, t) {
            return super::too_many(wait, "message byte budget exceeded");
        }
        let to = env.to.clone();
        let (evicted, durable) = match inner.store.enqueue(env.clone(), t) {
            Ok(s) if s.stored => (s.evicted, s.durable.expect("a stored message's durability")),
            // Idempotent: the relay already holds this exact message (an at-least-once
            // retry after a lost ACK) or it arrived already-expired. Success, but there
            // is nothing new to deliver live or wake for — the first arrival did that.
            // Returning 202 here is what stops the sender showing "Not sent" for a
            // message the recipient already received. But not before the held copy is on
            // disk: its first arrival may still be waiting for its commit (and is not
            // answered until then), so the held copy is written again — `INSERT OR
            // IGNORE`, nothing changes once the row is there — and the retry is answered
            // once that is committed. If this write is the one that makes it durable (the
            // first one failed), it is the one that hands it to the sockets.
            //
            // A late copy of a message its recipient already took, or one that arrived
            // expired, holds nothing — but is answered behind the writer all the same, as
            // a held copy is: were it answered at once, the answer's timing would tell
            // anyone who knows a mailbox and a message id whether its owner took it.
            Ok(_) => {
                let held = inner
                    .store
                    .held(&to, &env.msg_id)
                    .map(|(held, durable)| (held.clone(), durable.clone()));
                let Some((held, durable)) = held else {
                    let committed = inner.queue(Vec::new(), None, true);
                    break 'locked (committed, None, None);
                };
                durable.rewrite();
                let live = inner.live.get(to.as_str()).cloned().unwrap_or_default();
                let op = Op::Insert {
                    expires_at: held.expires_at,
                    env: held.clone(),
                };
                let after = deliver(held, durable.clone(), live);
                let committed = inner.queue(vec![op], Some(after), true);
                break 'locked (committed, None, Some(durable));
            }
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        };
        let live = inner.live.get(to.as_str()).cloned().unwrap_or_default();
        // Each outcome is named rather than collapsed into `Option` (E-10): "nobody is
        // registered", "a subscriber is already here", and "the budget refused it" are three
        // different answers to "why did the phone not ring", and they were indistinguishable.
        let wake = if wake_class == WakeClass::None {
            WakeDecision::ClassSilent
        } else if !live.is_empty() {
            WakeDecision::SubscriberLive
        } else {
            match inner.push.get_mut(to.as_str()) {
                None => WakeDecision::Unregistered,
                Some(sub) => match claim_wake(sub, wake_class, t, &state.config) {
                    Some(endpoint) => WakeDecision::Claimed(endpoint),
                    None => WakeDecision::Budgeted,
                },
            }
        };
        // Persist the queued message (envelope encrypted at rest) for offline durability,
        // and drop anything the mailbox shed to make room for it (SP-03) — otherwise a
        // restart reloads exactly the backlog the eviction was there to bound. One job,
        // so one transaction.
        let mut ops = Vec::with_capacity(1 + evicted.len());
        ops.extend(evicted.into_iter().map(|msg_id| Op::Delete {
            target: to.as_str().to_owned(),
            msg_id,
        }));
        ops.push(Op::Insert {
            env: env.clone(),
            expires_at: env.expires_at,
        });
        // Best-effort live push, once the message is committed (as before: a recipient
        // never holds what a crash could still take back). If the recipient is offline
        // this is simply empty and the message waits in the store until they connect.
        let after = deliver(env, durable.clone(), live);
        (
            inner.queue(ops, Some(after), true),
            Some(wake),
            Some(durable),
        )
    };
    let stored = match committed.wait().await {
        // This write failed, but another write of the same copy was committed: it is held,
        // and on disk.
        Err(Lost) if durable.as_ref().is_some_and(|d| d.is_stored()) => Ok(()),
        stored => stored,
    };
    if stored.is_err() {
        // Not stored, so not held: it was handed to nobody, its sender is told to send it
        // again, and memory agrees with the disk — unless another write of the same copy
        // (a retry's) is still in flight or was committed, which then holds it.
        if let Some(durable) = &durable {
            state
                .lock_inner()
                .store
                .drop_lost(&recipient, &msg_id, durable);
        }
    }

    // `None`: a retry or an expired arrival — the first arrival did the wake.
    if let Some(wake) = wake {
        log_wake(&recipient, wake_class, &wake, t);
        // Content-free wake for an offline recipient: constant per-class body,
        // fire-and-forget. The response never waits on the push provider. Fired even if
        // the write failed: the claim is spent, and its sender sends again at once.
        if let WakeDecision::Claimed(endpoint) = wake {
            fire_wake(&state, recipient, endpoint, wake_class);
        }
    }
    match stored {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(Lost) => not_stored(),
    }
}

/// The after-commit action of a write of `env`: settle its durability and, if this commit
/// is the one that made it durable, hand it to `live` — the recipient's sockets when the
/// write was submitted. A socket that connected later is handed it by its backlog, which
/// hands over only what is durable by then; so each socket gets it once, and none gets a
/// message that was not stored.
fn deliver(
    env: Envelope,
    durable: Arc<Durable>,
    live: Vec<tokio::sync::mpsc::UnboundedSender<String>>,
) -> After {
    Box::new(move |stored| {
        if !durable.settle(stored) || live.is_empty() {
            return;
        }
        if let Ok(frame) = serde_json::to_string(&ServerFrame::Message { envelope: env }) {
            for s in live {
                let _ = s.send(frame.clone());
            }
        }
    })
}

/// The message could not be written to disk (a failing disk; the writer said why): not
/// acknowledged, so the sender sends it again — and the retry stores it afresh (or, if the
/// relay still holds it, writes the held copy again).
fn not_stored() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "message not stored, send it again",
    )
        .into_response()
}

/// Control wakes allowed back to back, before the refill rate applies.
///
/// One answered call produces a handful — the winner, the terminal to the caller, the
/// sibling self-terminals — usually inside the same second, and dropping any of them can
/// leave a phone ringing. Eight covers that with room to spare and still bounds a sender
/// that simply keeps posting.
pub const CONTROL_WAKE_BURST: u32 = 8;

/// Spend one call-control wake against this recipient's bucket, refilling it first.
///
/// A plain min-interval was the wrong shape: a real call's controls arrive together, and a
/// second-resolution throttle merges exactly the burst that must not be merged. A bucket
/// separates the two cases — a call's worth of controls passes at once, a stream does not.
/// Spend one wake against a rolling one-hour ceiling. `true` = allowed and charged.
///
/// This is the per-recipient budget SP-09 needs: `Envelope.wake` is attacker-chosen and
/// sealed sender means the relay cannot attribute the sender, so the only thing it can
/// bound is how many high-priority wakes ONE MAILBOX absorbs. A counter rather than a
/// rate on purpose — the first offer must still ring immediately through Doze, so only
/// the sustained flood is capped, never the first event.
fn hourly_ceiling(window: &mut (u64, u32), t: u64, limit: u32) -> bool {
    const WINDOW: u64 = 3600;
    if t.saturating_sub(window.0) >= WINDOW {
        *window = (t, 0);
    }
    if window.1 >= limit {
        return false;
    }
    window.1 += 1;
    true
}

fn control_budget(sub: &mut PushSub, t: u64, config: &Config) -> bool {
    let interval = config.control_wake_min_secs.max(1);
    let repaid = t.saturating_sub(sub.last_wake_control) / interval;
    sub.control_wake_debt = sub
        .control_wake_debt
        .saturating_sub(repaid.min(u64::from(u32::MAX)) as u32);
    if sub.control_wake_debt >= CONTROL_WAKE_BURST {
        return false;
    }
    sub.control_wake_debt += 1;
    sub.last_wake_control = t;
    true
}

/// Decide whether this envelope earns a wake for `sub`, stamping the per-class
/// timestamp when it does. Pure per-subscription policy:
/// * `None`   — never wake (receipts, typing, self-sync traffic).
/// * `Normal` — debounced by `wake_debounce_secs` (a burst rides one wake).
/// * `Call`   — bypasses the message debounce; own tiny min-interval
///   (`call_wake_min_secs`) so offer spam can't become a battery DoS.
/// * `CallControl` — a token bucket of its own ([`control_budget`]), so a cancellation is
///   never swallowed by a ring-offer's debounce, one call's controls all get through, and
///   a flood is still bounded.
pub(crate) fn claim_wake(
    sub: &mut PushSub,
    class: WakeClass,
    t: u64,
    config: &Config,
) -> Option<String> {
    let due = match class {
        WakeClass::None => false,
        WakeClass::Normal => t.saturating_sub(sub.last_wake_normal) >= config.wake_debounce_secs,
        // Both high-priority classes pass their own shape AND the per-recipient hourly
        // ceiling (SP-09). The min-interval/bucket bounds how *close together* wakes may
        // be; the ceiling bounds how many there may be at all, which is what a battery
        // drain is. Order matters: the ceiling is charged only for a wake that would
        // otherwise be granted, so a debounced burst does not eat the hour's budget.
        WakeClass::Call => {
            t.saturating_sub(sub.last_wake_call) >= config.call_wake_min_secs
                && hourly_ceiling(&mut sub.call_window, t, config.call_wakes_per_hour)
        }
        WakeClass::CallControl => {
            control_budget(sub, t, config)
                && hourly_ceiling(&mut sub.control_window, t, config.control_wakes_per_hour)
        }
    };
    if !due {
        return None;
    }
    match class {
        WakeClass::Normal => sub.last_wake_normal = t,
        WakeClass::Call => sub.last_wake_call = t,
        WakeClass::CallControl => {} // spent inside `control_budget`
        WakeClass::None => unreachable!("None is never due"),
    }
    Some(sub.endpoint.clone())
}

/// What the transport did with a wake the relay claimed and sent (E-10).
pub(crate) fn log_wake_outcome(
    recipient: &IdentityHash,
    class: WakeClass,
    outcome: crate::push::WakeOutcome,
) {
    if !wake_log_enabled() {
        return;
    }
    let Some(_) = wake_log_slot(now()) else {
        return;
    };
    // Boundary-safe (SP-17): a validated hash is ASCII, but the log line must not be the
    // thing that decides whether validation happened upstream — a byte slice at index 8
    // panics on any multibyte input.
    let short: String = recipient.as_str().chars().take(8).collect();
    let tag = match outcome {
        crate::push::WakeOutcome::Sent => "sent",
        crate::push::WakeOutcome::DeadToken => "dead-token (push row dropped)",
        crate::push::WakeOutcome::Transient => "transport-failed (dropped)",
    };
    println!("[wake] {short} class={class:?} {tag}");
}

/// Dispatch one wake to its transport: `fcm:<token>` endpoints go through the FCM
/// adapter (which self-heals dead tokens by dropping the push row); anything else is
/// the webhook POST with the constant per-class body. Fire-and-forget either way.
pub(crate) fn fire_wake(
    state: &AppState,
    recipient: IdentityHash,
    endpoint: String,
    class: WakeClass,
) {
    if let Some(token) = endpoint.strip_prefix("fcm:") {
        let Some(fcm) = state.fcm.clone() else {
            return; // registration was gated on config, so this can't happen in practice
        };
        let token = token.to_string();
        let state = state.clone();
        let endpoint_full = endpoint.clone();
        tokio::spawn(async move {
            let outcome = fcm.wake(&token, class).await;
            // The transport's answer, which nothing recorded before (E-10). A wake the
            // relay claimed, sent, and had refused or dropped by FCM looked exactly like a
            // wake that arrived — from here *and* from the device, which cannot report
            // something it never received.
            log_wake_outcome(&recipient, class, outcome);
            if outcome == crate::push::WakeOutcome::DeadToken {
                let mut inner = state.lock_inner();
                // Remove only if the row still holds this exact token (the device may
                // have re-registered a fresh one meanwhile).
                let stale = inner
                    .push
                    .get(recipient.as_str())
                    .is_some_and(|s| s.endpoint == endpoint_full);
                if stale {
                    inner.push.remove(recipient.as_str());
                    if let Some(db) = &inner.db {
                        let _ = db.delete_push(recipient.as_str());
                    }
                }
            }
        });
    } else {
        let body = class.wake_body();
        tokio::spawn(async move {
            let sent = crate::http::push::push_client()
                .post(endpoint)
                .body(body)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success());
            // A UnifiedPush distributor that refuses or is unreachable was silent too
            // (E-10) — and on a de-Googled phone this is the *only* wake transport, so it
            // is the one whose failures matter most.
            log_wake_outcome(
                &recipient,
                class,
                if sent {
                    crate::push::WakeOutcome::Sent
                } else {
                    crate::push::WakeOutcome::Transient
                },
            );
        });
    }
}

#[cfg(test)]
mod wake_log_tests {
    use super::*;

    /// E-10: the per-second cap must say what it swallowed.
    ///
    /// A log that silently drops lines under load is its own dishonesty — the operator
    /// reading it cannot tell "nothing happened" from "too much happened", which is the
    /// exact confusion this whole facility exists to remove.
    #[test]
    fn the_wake_log_cap_reports_what_it_suppressed() {
        // A second of its own, so the shared window cannot be disturbed by another test.
        let t = 4_000_000_000;
        assert_eq!(
            wake_log_slot(t),
            Some(0),
            "the first line of a new second always gets through"
        );
        for _ in 1..WAKE_LOG_PER_SEC {
            assert_eq!(wake_log_slot(t), Some(0));
        }
        assert_eq!(wake_log_slot(t), None, "past the cap, lines are dropped");
        assert_eq!(wake_log_slot(t), None);
        // Rolling over reports the two that were dropped, and starts counting again.
        assert_eq!(wake_log_slot(t + 1), Some(2));
    }

    /// Each outcome is its own answer to "why did the phone not ring". Collapsing any two
    /// of them is what made the last device round unreadable.
    #[test]
    fn every_wake_decision_is_distinguishable() {
        let tags = [
            WakeDecision::Claimed(String::new()).tag(),
            WakeDecision::ClassSilent.tag(),
            WakeDecision::SubscriberLive.tag(),
            WakeDecision::Unregistered.tag(),
            WakeDecision::Budgeted.tag(),
        ];
        let unique: std::collections::HashSet<_> = tags.iter().collect();
        assert_eq!(unique.len(), tags.len());
    }

    /// Off unless the operator asks for it: a blind relay's journal must not become a
    /// delivery-metadata archive by default (`internal/CALL_PLAN.md` §4.5).
    #[test]
    fn wake_logging_is_opt_in() {
        if std::env::var("WAKE_LOG").is_err() {
            assert!(!wake_log_enabled());
        }
    }
}
