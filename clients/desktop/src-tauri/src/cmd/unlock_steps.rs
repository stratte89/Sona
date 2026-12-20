//! The relay's part of an unlock, done without holding the session.
//!
//! An unlock used to run its relay steps — the capability probe, the self-audit (and the
//! registration it can lead to), the one-time-key top-up — one after another under the
//! session lock. Each was bounded ([`UNLOCK_STEP`]: a request written into a connection that
//! died with the network does not return for minutes), but in a row, so with no network
//! every command waited about thirty seconds behind the lock. Nothing an unlock makes usable
//! needs their answers: once the vault is open and the history loaded, chats can be opened,
//! read, written and queued. So the unlock installs the account and returns, and these run
//! beside it — every request off the lock, the lock taken only to write down what a step
//! established — and each is tried again until it has done its part, so an unlock made
//! offline completes its steps when the network comes back instead of at the next unlock.
//!
//! Two parts must hold the account: minting the top-up's one-time keys (sealed into the
//! vault before the upload, which then goes out without the lock, the same batch however
//! many attempts it takes), and a registration, which runs only when the relay has just
//! answered that it holds no binding for this account (a relay that lost its log) — so the
//! relay is there; it stays bounded.
//!
//! The multi-device capability decides how everything is sent, so a send must not run on a
//! guess: it is read from the account itself when that says (a linked device, or a
//! published roster), else the relay's last answer kept in the prefs is installed with the
//! account; only when neither says (the first unlock of a single-device account after an
//! update, or on a new relay) is the probe waited for — bounded, as before.

use std::time::Duration;

use crate::cmd::setup::{unlock_step_late, UNLOCK_STEP};
use crate::*;

/// The first wait before a step that did not get through is tried again; it doubles up to
/// [`LAST_RETRY`], for at most [`ROUNDS`] rounds (the next unlock starts over).
#[cfg(not(test))]
const FIRST_RETRY: Duration = Duration::from_secs(2);
#[cfg(test)]
const FIRST_RETRY: Duration = Duration::from_millis(200);
#[cfg(not(test))]
const LAST_RETRY: Duration = Duration::from_secs(300);
#[cfg(test)]
const LAST_RETRY: Duration = Duration::from_millis(500);
const ROUNDS: u32 = 16;

/// Ask the relay whether it supports multi-device (`/v1/capabilities`). Best-effort: an
/// old relay 404s and we stay single-device; so does an unreachable one.
pub(crate) async fn detect_capabilities(client: &Client) -> bool {
    probe_multi_device(client).await.unwrap_or(false)
}

/// The relay's multi-device capability, or `None` when it could not be asked (an old relay
/// that has no capabilities answers — that is `Some(false)`).
pub(crate) async fn probe_multi_device(client: &Client) -> Option<bool> {
    client
        .server_capabilities()
        .await
        .ok()
        .map(|caps| caps.iter().any(|c| c == multidevice::CAP_MULTI_DEVICE))
}

/// The relay answered: use it, and keep it for the next unlock.
pub(crate) fn remember_multi_device(s: &mut Session, multi: bool) {
    s.multi_device = multi;
    if s.prefs.relay_multi_device != Some(multi) {
        s.prefs.relay_multi_device = Some(multi);
        let _ = s.save_prefs();
    }
}

/// At the unlock, under the lock: the capability as the account shows it, else as the relay
/// last answered it. With neither, ask now (bounded); if that does not get through either, the session keeps
/// what it had and [`spawn`]'s steps ask again.
pub(crate) async fn install_multi_device(s: &mut Session) {
    // A linked device, or a primary that has published a roster of its devices, is on a
    // multi-device relay: no need to wait for it to say so (the steps confirm it). This
    // comes before a kept answer: a kept "single-device" can only be an answer without the
    // capability (an old relay, or a proxy's error page read as an empty list), and the
    // account's own devices outweigh it — sending on the 1:1 path would leave them out.
    if !s.history.is_primary_device() || s.history.self_roster_seq().is_some() {
        s.multi_device = true;
        return;
    }
    if let Some(multi) = s.prefs.relay_multi_device {
        s.multi_device = multi;
        return;
    }
    let Some(client) = s.client.clone() else {
        return;
    };
    match tokio::time::timeout(UNLOCK_STEP, probe_multi_device(&client)).await {
        Ok(Some(multi)) => remember_multi_device(s, multi),
        Ok(None) => crate::diag!("[unlock] the relay's capabilities could not be read: later"),
        Err(_) => unlock_step_late("capabilities"),
    }
}

/// Is the session still the unlock `unlock` (not locked, not unlocked again since)?
fn current(s: &Session, unlock: u64) -> bool {
    s.account.is_some() && s.unlock_seq == unlock
}

/// What the steps need to know of the session, read afresh each round (the client is
/// rebuilt when the proxy setting changes).
struct Who {
    client: Arc<Client>,
    primary: bool,
    /// The account's mailbox (its identity hash): the binding's name.
    hash: String,
    /// The mailbox whose one-time keys this device keeps: the account's on the primary,
    /// its own device mailbox on a linked device.
    mailbox: String,
}

async fn who(inner: &Arc<Mutex<Session>>, unlock: u64) -> Option<Who> {
    let s = inner.lock().await;
    if !current(&s, unlock) {
        return None;
    }
    let client = s.client.clone()?;
    let account = s.account.as_ref()?;
    let primary = s.history.is_primary_device();
    let hash = account.identity_hash().as_str().to_string();
    let mailbox = if primary {
        hash.clone()
    } else {
        client
            .device_mailbox(account.account_id(), &s.history.self_device_id())
            .ok()?
    };
    Some(Who {
        client,
        primary,
        hash,
        mailbox,
    })
}

/// Run the unlock `unlock`'s relay steps beside it (see the module doc).
pub(crate) fn spawn(inner: &Arc<Mutex<Session>>, unlock: u64) {
    let inner = inner.clone();
    eng().spawn(async move { run(&inner, unlock).await });
}

#[derive(Default)]
struct Done {
    capabilities: bool,
    binding: bool,
    keys: bool,
}

pub(crate) async fn run(inner: &Arc<Mutex<Session>>, unlock: u64) {
    let mut done = Done::default();
    // A batch minted and sealed into the vault, not yet sent.
    let mut batch: Option<client_core::OneTimeKeys> = None;
    let mut wait = FIRST_RETRY;
    for round in 1..=ROUNDS {
        // Read before each step: a lock (or another unlock) ends them between any two.
        if !done.capabilities {
            let Some(who) = who(inner, unlock).await else {
                return;
            };
            done.capabilities = capabilities(inner, unlock, &who).await;
        }
        // The binding before the keys, as a registration uploads keys of its own.
        if !done.binding {
            let Some(who) = who(inner, unlock).await else {
                return;
            };
            done.binding = !who.primary || binding(inner, unlock, &who).await;
        }
        if !done.keys {
            let Some(who) = who(inner, unlock).await else {
                return;
            };
            done.keys = keys(inner, unlock, &who, &mut batch).await;
        }
        if done.capabilities && done.binding && done.keys {
            if round > 1 {
                crate::diag!("[unlock] the relay steps finished (round {round})");
                // The network came back after the unlock: what the unlock started once and
                // could not do offline, again (both are no-ops when nothing changed).
                spawn_push_registration(inner);
                maybe_auto_delivery_mode(inner).await;
            }
            return;
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(LAST_RETRY);
    }
    crate::diag!("[unlock] the relay steps did not get through: left for the next unlock");
}

async fn capabilities(inner: &Arc<Mutex<Session>>, unlock: u64, who: &Who) -> bool {
    match tokio::time::timeout(UNLOCK_STEP, probe_multi_device(&who.client)).await {
        Ok(Some(multi)) => {
            let mut s = inner.lock().await;
            if current(&s, unlock) {
                remember_multi_device(&mut s, multi);
            }
            true
        }
        Ok(None) => false,
        Err(_) => {
            unlock_step_late("capabilities");
            false
        }
    }
}

/// Self-heal a relay that lost our binding (e.g. a non-persistent relay restarted): the
/// vault outlives the relay's KT log, and without the binding nobody can discover us and
/// the self-audit reads "not registered". `register` is idempotent for a name we own (and
/// reclaims through a release). Tried once per unlock once the relay has answered.
async fn binding(inner: &Arc<Mutex<Session>>, unlock: u64, who: &Who) -> bool {
    match tokio::time::timeout(UNLOCK_STEP, who.client.binding_published(&who.hash)).await {
        Ok(Ok(true)) => true,
        Ok(Ok(false)) => {
            let mut s = inner.lock().await;
            if !current(&s, unlock) {
                return true;
            }
            let Some(account) = s.account.as_mut() else {
                return true;
            };
            let register = who.client.register(account, 20);
            match tokio::time::timeout(UNLOCK_STEP, register).await {
                Ok(Ok(())) => crate::diag!("[unlock] the relay had no binding for us: registered"),
                Ok(Err(e)) => crate::diag!("[unlock] registering again failed: {e}"),
                Err(_) => unlock_step_late("registration"),
            }
            // It minted keys either way: into the vault with them.
            let _ = s.persist();
            true
        }
        Ok(Err(_)) => false,
        Err(_) => {
            unlock_step_late("self-audit");
            false
        }
    }
}

/// Best-effort key top-up so peers can keep starting sessions with us.
async fn keys(
    inner: &Arc<Mutex<Session>>,
    unlock: u64,
    who: &Who,
    batch: &mut Option<client_core::OneTimeKeys>,
) -> bool {
    if batch.is_none() {
        let ask = who.client.one_time_key_need(&who.mailbox, 20);
        let need = match tokio::time::timeout(UNLOCK_STEP, ask).await {
            Ok(Ok(need)) => need,
            Ok(Err(_)) => return false,
            Err(_) => {
                unlock_step_late("key top-up");
                return false;
            }
        };
        if need == 0 {
            return true;
        }
        let mut s = inner.lock().await;
        if !current(&s, unlock) {
            return true;
        }
        let Some(account) = s.account.as_mut() else {
            return true;
        };
        let minted = Client::sign_one_time_keys(account, &who.mailbox, need);
        // Sealed into the vault before the relay can hand any of them out.
        if s.persist().is_err() {
            return true;
        }
        *batch = Some(minted);
    }
    let Some(minted) = batch.as_ref() else {
        return true;
    };
    // A lock (or another unlock) since the batch was minted ends the steps here too.
    if !current(&*inner.lock().await, unlock) {
        *batch = None;
        return true;
    }
    let uploaded = tokio::time::timeout(UNLOCK_STEP, who.client.upload_one_time_keys(minted)).await;
    // Never sent twice: an upload whose answer was lost may have landed, and the relay re-adds
    // a key of a batch sent again even when it has already handed it out — two peers on one
    // key, the second one's first message unopenable. The next round asks again and mints
    // afresh if the stock is still low.
    *batch = None;
    match uploaded {
        Ok(Ok(())) => true,
        Ok(Err(_)) => false,
        Err(_) => {
            unlock_step_late("key upload");
            false
        }
    }
}
