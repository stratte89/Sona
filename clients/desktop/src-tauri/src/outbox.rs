//! The call-control outbox: claims, winners, terminals — short-lived and urgent, queued
//! durably before their first post and dropped only once the relay has them.
//!
//! Each control due is **pursued** by one task until the relay answers it or it expires. An
//! attempt is bounded ([`POST_TIMEOUT`]): the HTTP client has no timeout of its own, and a
//! post on a path that died — a hand-over, a network that drops everything — never returns.
//! While an attempt has no answer, a fresh one goes out every [`AGAIN_AFTER`], alongside it
//! (that one may be on a connection that will never answer, and the network may be back),
//! and at once when there is a sign the network is back (`Engine::network_back`).
//!
//! This is what a hang-up made while the network was gone depends on. It used to be posted
//! once, on a connection opened into the outage that never answered and was never given up:
//! the outbox waited on it for good, the terminal expired in the queue, and the other end —
//! resuming the call — showed "reconnecting…" until its window closed, minutes after this
//! end was reachable again.
//!
//! Only the relay **answering** counts toward a control's attempts: a refusal backs off and
//! gives up as before (`History::call_outbox_settle`); not getting through does not use up
//! anything — it is bounded by the control's own expiry.

use std::collections::HashSet;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use crate::*;

/// One attempt may take this long (see the module docs). As long as a resume offer's.
const POST_TIMEOUT: Duration = Duration::from_secs(8);
/// A control with no answer yet is posted again this soon (see the module docs).
const AGAIN_AFTER: Duration = Duration::from_secs(3);
/// At most this many attempts at one control out at once.
const MAX_OUT: usize = 3;

/// The controls being pursued right now (msg id, recipient mailbox): a drain that finds one
/// leaves it to its pursuit.
fn pursued() -> &'static StdMutex<HashSet<(String, String)>> {
    static PURSUED: std::sync::OnceLock<StdMutex<HashSet<(String, String)>>> =
        std::sync::OnceLock::new();
    PURSUED.get_or_init(Default::default)
}

/// Controls handed over at a lock ([`hand_over_at_lock`]): no longer the vault's, posted to the
/// end by their pursuit without asking the history whether they are still due.
fn handed_over() -> &'static StdMutex<HashSet<(String, String)>> {
    static HANDED: std::sync::OnceLock<StdMutex<HashSet<(String, String)>>> =
        std::sync::OnceLock::new();
    HANDED.get_or_init(Default::default)
}

/// A queued control, by its msg id and recipient mailbox.
pub(crate) fn control_key(envelope: &client_core::Envelope) -> (String, String) {
    (envelope.msg_id.clone(), envelope.to.as_str().to_string())
}

/// The controls queued and not yet taken by the relay, by [`control_key`]. Read under the
/// same lock as a send, the difference is exactly what that send queued: no drain can run
/// in between.
pub(crate) fn queued_controls(s: &Session) -> HashSet<(String, String)> {
    s.history
        .call_outbox_due(now_secs())
        .iter()
        .map(control_key)
        .collect()
}

fn schedule_call_outbox_retry(client: Arc<Client>, due_at: u64) {
    let inner = eng().session.clone();
    eng().spawn(async move {
        tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_secs(
                due_at.saturating_sub(now_secs()),
            )) => {}
            () = eng().network_back() => {}
        }
        drain_call_outbox(&inner, &client).await;
    });
}

/// Queue call controls before their first network attempt, then remove only relay-
/// accepted copies. Failures remain encrypted in the short-lived bounded outbox and are
/// retried on their backoff deadline.
pub(crate) fn post_call_controls(
    client: &Arc<Client>,
    s: &mut Session,
    envelopes: &[client_core::Envelope],
) -> Vec<Result<(), String>> {
    if envelopes.is_empty() {
        return Vec::new();
    }
    let now = now_secs();
    let queued = s.history.call_outbox_push(envelopes, now);
    if let Err(error) = s.persist() {
        return (0..envelopes.len()).map(|_| Err(error.clone())).collect();
    }
    // The first attempt uses the same unlocked drain as every retry. Callers commonly
    // hold `Session` while constructing control state; scheduling instead of posting
    // here guarantees HTTP never extends that critical section.
    schedule_call_outbox_retry(client.clone(), now);
    queued
        .into_iter()
        .map(|queued| {
            if queued {
                Ok(())
            } else {
                Err("call control was rejected by the durable outbox".into())
            }
        })
        .collect()
}

/// Pursue every due call control that is not already being pursued, without holding the
/// session mutex over relay posts.
pub(crate) async fn drain_call_outbox(inner: &Arc<Mutex<Session>>, client: &Arc<Client>) {
    let due = {
        let mut s = inner.lock().await;
        if !s
            .client
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, client))
        {
            return;
        }
        if s.history.call_outbox_reap(now_secs()) > 0 {
            let _ = s.persist();
        }
        s.history.call_outbox_due(now_secs())
    };
    for envelope in due {
        spawn_pursuit(inner, client, envelope);
    }
}

/// One pursuit per control: none if one is already running (it carries on, also through a
/// lock that hands its control over).
fn spawn_pursuit(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    envelope: client_core::Envelope,
) {
    let key = control_key(&envelope);
    if !pursued().lock().unwrap().insert(key.clone()) {
        return;
    }
    let (inner, client) = (inner.clone(), client.clone());
    eng().spawn(async move {
        pursue(&inner, &client, &envelope).await;
        pursued().lock().unwrap().remove(&key);
        handed_over().lock().unwrap().remove(&key);
    });
}

/// Post one control until the relay answers it, or it is no longer this outbox's to post.
async fn pursue(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    envelope: &client_core::Envelope,
) {
    let key = control_key(envelope);
    let handed = || handed_over().lock().unwrap().contains(&key);
    let mut out = tokio::task::JoinSet::new();
    let mut last: Option<tokio::time::Instant> = None;
    loop {
        // Asked again after the history said no: a lock hands its controls over in the same
        // step that drops the history, so one gone from the history is either over or handed.
        if handed() {
            if envelope.expires_at.is_none_or(|at| at <= now_secs()) {
                return;
            }
        } else if !still_due(inner, client, envelope).await && !handed() {
            return;
        }
        let ready = last.is_none_or(|at| at.elapsed() >= AGAIN_AFTER);
        if ready && out.len() < MAX_OUT {
            let (client, envelope) = (client.clone(), envelope.clone());
            out.spawn(async move { attempt(&client, &envelope).await });
            last = Some(tokio::time::Instant::now());
        }
        // With every slot taken, the next goes when one of them gives up.
        let next = if out.len() < MAX_OUT {
            last.map_or_else(tokio::time::Instant::now, |at| at + AGAIN_AFTER)
        } else {
            tokio::time::Instant::now() + POST_TIMEOUT
        };
        tokio::select! {
            answer = out.join_next(), if !out.is_empty() => {
                if let Some(Ok(Some(accepted))) = answer {
                    // A handed-over control is no longer in any history to settle.
                    if !handed() {
                        settle(inner, client, envelope, accepted).await;
                    }
                    return;
                }
            }
            () = tokio::time::sleep_until(next) => {}
            () = eng().network_back() => last = None,
        }
    }
}

/// The vault is locking: what the outbox still has to post goes out without it, and leaves
/// the vault.
///
/// Every pursuit reads the queue from the vault's history, which the lock drops — so the
/// controls a lock's own hang-up just queued (the terminal of a call that was resuming, a
/// group call's leave) would go nowhere, and the other end would wait out its window. They
/// are sealed already: posting them needs no keys. So the due ones are taken out of the
/// history — **and the vault written**, under the lock the caller holds — and pursued to the
/// end without it: until the relay answers or they expire, a pursuit already running for one
/// carrying on instead of a second. Each is posted by one pursuit, and never again after the
/// next unlock: a sealed control the receiver has already opened cannot be opened a second
/// time, and a second copy reaching it after the first was taken reads there as "a message
/// that could not be decrypted".
///
/// Called with the session lock held and the account still in place.
pub(crate) fn hand_over_at_lock(inner: &Arc<Mutex<Session>>, s: &mut Session) {
    let Some(client) = s.client.clone() else {
        return;
    };
    let now = now_secs();
    let due = s.history.call_outbox_due(now);
    if due.is_empty() {
        return;
    }
    let taken: Vec<_> = due.iter().map(|e| (e.clone(), true)).collect();
    s.history.call_outbox_settle(&taken, now);
    if let Err(error) = s.persist() {
        crate::diag!(
            "[call] lock: the vault kept {} control(s) it handed over: {error}",
            due.len()
        );
    }
    for envelope in due {
        handed_over().lock().unwrap().insert(control_key(&envelope));
        spawn_pursuit(inner, &client, envelope);
    }
}

/// One attempt: `Some(accepted)` once the relay answered, `None` if it never did — no route,
/// or a connection that does not answer within [`POST_TIMEOUT`].
async fn attempt(client: &Client, envelope: &client_core::Envelope) -> Option<bool> {
    match tokio::time::timeout(POST_TIMEOUT, client.post_envelope(envelope)).await {
        Ok(Ok(())) => Some(true),
        Ok(Err(client_core::ClientError::Status(_))) => Some(false),
        Ok(Err(_)) | Err(_) => None,
    }
}

/// Still this session's to post, and still due: not taken by the relay through another
/// path, not expired, not gone with a locked vault's history.
async fn still_due(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    envelope: &client_core::Envelope,
) -> bool {
    let s = inner.lock().await;
    s.client
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, client))
        && s.history
            .call_outbox_due(now_secs())
            .iter()
            .any(|due| control_key(due) == control_key(envelope))
}

/// The relay answered: accepted, the control is done; refused, it backs off (and gives up
/// after its last attempt) as the outbox decides.
async fn settle(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    envelope: &client_core::Envelope,
    accepted: bool,
) {
    let next_due = {
        let mut s = inner.lock().await;
        s.history
            .call_outbox_settle(&[(envelope.clone(), accepted)], now_secs());
        let next_due = s.history.call_outbox_next_due(now_secs());
        let _ = s.persist();
        next_due
    };
    if let Some(due_at) = next_due.filter(|_| !accepted) {
        schedule_call_outbox_retry(client.clone(), due_at);
    }
}
