//! Sending through the relay's rate refusals: a `429` is "later", not "failed".
//!
//! The relay meters each client address per one-minute window. When it refuses, a message
//! stays in its "sending" state while client-core posts the same sealed envelope again once
//! the window opens (`Client::post_envelope_patient`), so nothing is delivered twice. Three
//! things around that live here:
//!
//! * **One conversation's sends go out in the order they were made**
//!   ([`conversation_turn`]): a later message never overtakes one still waiting — the
//!   receiver shows its thread in arrival order.
//! * **The KT resolves a send needs are made before the session lock is taken**
//!   ([`warm_routes`]), patiently; the sealing under the lock then finds them and asks the
//!   relay nothing.
//! * **Self-sync copies of a message that did not get out are withdrawn**
//!   ([`queue_self_sync`] / [`settle_self_sync`]) if they are still queued. They are not
//!   held back longer than their usual jitter: an envelope sealed to one of our devices and
//!   posted long after later ones to it could no longer be decrypted there (see
//!   `Client::post_envelope_patient`), so a copy can still go out for a message whose
//!   patience later runs out — the case is in `internal/NOTES.md`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use client_core::{Client, Envelope};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::*;

fn turns() -> &'static StdMutex<HashMap<String, Arc<Mutex<()>>>> {
    static TURNS: std::sync::OnceLock<StdMutex<HashMap<String, Arc<Mutex<()>>>>> =
        std::sync::OnceLock::new();
    TURNS.get_or_init(Default::default)
}

/// Wait for this conversation's turn to send; hold the guard until the send is over (posted
/// and recorded, or failed). Turns are taken in the order they were asked for (a fair
/// mutex), so sends to one conversation leave in the order the user made them, however long
/// one of them waits on the relay. `conversation` is any stable key for it (`u:<name>`,
/// `g:<group id>`).
pub(crate) async fn conversation_turn(conversation: &str) -> OwnedMutexGuard<()> {
    let turn = {
        let mut turns = turns().lock().unwrap();
        // Forget conversations nobody is sending to or waiting on.
        turns.retain(|_, t| Arc::strong_count(t) > 1);
        turns
            .entry(conversation.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    };
    turn.lock_owned().await
}

/// Resolve `usernames`' devices (KT-verified) with no lock held, waiting out rate refusals,
/// so the sealing that follows under the session lock reuses them instead of asking the
/// relay — and a refusal never holds the session lock. Multi-device sessions only (the
/// single-device path resolves nothing per send). Best effort.
pub(crate) async fn warm_routes(inner: &Arc<Mutex<Session>>, mut usernames: Vec<String>) {
    let (client, me) = {
        let s = inner.lock().await;
        if !s.multi_device {
            return;
        }
        let (Some(client), Some(account)) = (s.client.clone(), s.account.as_ref()) else {
            return;
        };
        (client, account.account_id().to_string())
    };
    if !usernames.contains(&me) {
        usernames.push(me);
    }
    client.warm_routes_patiently(&usernames).await;
}

/// Queue a fan-out's self-sync copies durably with their privacy jitter, before anything
/// is posted (a kill mid-send must not lose them). Returns the jitter (`None`: nothing
/// queued). The caller persists.
pub(crate) fn queue_self_sync(s: &mut Session, deferred: &[Envelope]) -> Option<u64> {
    if deferred.is_empty() {
        return None;
    }
    let jitter = self_sync_jitter_secs();
    s.history
        .outbox_push(deferred.to_vec(), now_secs() + jitter);
    Some(jitter)
}

/// Post a fan-out's copies to the peer's devices patiently, then settle its self-sync copies:
/// drained after their jitter once those are in, withdrawn (if still queued) if not.
pub(crate) async fn post_fanout(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    immediate: &[Envelope],
    deferred: &[Envelope],
    jitter: Option<u64>,
) -> Result<(), String> {
    let posted = client.post_envelopes_patient(immediate).await;
    if let Some(j) = jitter {
        settle_self_sync(inner, client, deferred, posted.is_ok(), j).await;
    }
    posted.map_err(|e| e.to_string())
}

/// The second half of [`queue_self_sync`].
pub(crate) async fn settle_self_sync(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    deferred: &[Envelope],
    sent: bool,
    jitter: u64,
) {
    {
        let mut s = inner.lock().await;
        if !s
            .client
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, client))
        {
            return; // replaced meanwhile
        }
        if s.account.is_none() {
            return; // locked meanwhile: the vault's outbox is not loaded
        }
        if !sent {
            for env in deferred {
                s.history.outbox_ack(env);
            }
            let _ = s.persist();
        }
    }
    if sent {
        spawn_outbox_drain(inner.clone(), client.clone(), jitter + 1);
    }
}

/// How long a copy held in the outbox for an outcome ([`settle_held_copies`]) waits at most:
/// past the patience of the posts it waits for, it goes anyway (an app killed meanwhile
/// leaves nobody to release it, and it must not hold its device's queue for good).
pub(crate) fn hold_until() -> u64 {
    now_secs() + client_core::PATIENCE.as_secs() + 30
}

/// Settle copies held in the outbox until `sent` was known (a group message's copies to our
/// own devices, queued behind a copy still waiting there): released to go in their turn,
/// or withdrawn — and in either case a drain started, for them or for what they held back.
pub(crate) async fn settle_held_copies(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    held: &[Envelope],
    sent: bool,
) {
    {
        let mut s = inner.lock().await;
        if !is_current(&s, client) || s.account.is_none() {
            return; // replaced or locked meanwhile: the hold runs out by itself
        }
        if sent {
            s.history.outbox_set_due(held, 0);
        } else {
            for env in held {
                s.history.outbox_ack(env);
            }
        }
        let _ = s.persist();
    }
    spawn_outbox_drain(inner.clone(), client.clone(), 0);
}

#[cfg(test)]
#[path = "patient_tests.rs"]
mod tests;
