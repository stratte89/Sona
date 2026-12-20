//! A command's relay round trips, made with the session lock released.
//!
//! Every command, the page's status polls included, waits for the session lock. A command
//! that held it across a request froze the whole app for as long as the request took — with
//! the network gone, a pooled connection that died with it, or a captive portal, that was
//! minutes, or for ever where something on the path accepts and never answers. The commands
//! a page runs by itself (after an unlock, on opening a chat) and a 1:1 send therefore read
//! what they need under the lock, release it for the network, and take it back to record —
//! checking first that the session is still the one they read ([`Snapshot::holds`]).

use client_core::Reuse;
use tokio::sync::MutexGuard;

use crate::*;

/// What a command read the session as, before releasing the lock for the network.
pub(crate) struct Snapshot {
    /// The unlock it read: a lock, or another unlock, changes it.
    unlock: u64,
    /// The relay client: replaced when the relay or the proxy setting changes.
    pub(crate) client: Arc<Client>,
}

impl Snapshot {
    /// The session as it is now; it must be unlocked and configured.
    pub(crate) fn take(s: &Session) -> Result<Self, String> {
        let client = s.client.clone().ok_or("not configured")?;
        if s.account.is_none() {
            return Err("locked".into());
        }
        Ok(Self {
            unlock: s.unlock_seq,
            client,
        })
    }

    /// Is the session, with the lock taken back, still the one read? Not locked or unlocked
    /// again since, the same relay and route, and this device not unlinked meanwhile.
    pub(crate) fn holds(&self, s: &Session) -> Result<(), String> {
        if s.account.is_none() || s.unlock_seq != self.unlock {
            return Err("locked".into());
        }
        if !is_current(s, &self.client) {
            return Err("the relay settings changed meanwhile — try again".into());
        }
        if s.history.revoked() {
            return Err("this device was unlinked from the account — relink to continue".into());
        }
        Ok(())
    }
}

/// The rosters for a fan-out to `peer_username` (and to our own other devices), with every
/// device session it needs opened: the relay asked with the lock released — patiently, and
/// a kept resolve used again as `reuse` allows (`Client::fetch_fan_routes`: a message's
/// only while the log is unchanged; `fetch_receipt_routes`: a read receipt's for a few
/// seconds) — the lock taken only to pin them, to see which sessions are missing and to
/// install them. A reused roster the pin refuses is asked for again, fresh, before anything
/// fails.
///
/// Returns with the lock held and the rosters just pinned under it, for the caller to seal
/// the fan-out (`prepare_*_fanout_routed`) before anything else can move the pin: the
/// sealing pins them once more, against the history as it is then, and that check fails
/// closed.
pub(crate) async fn fan_routes<'a>(
    inner: &'a Arc<Mutex<Session>>,
    snap: &Snapshot,
    peer_username: &str,
    reuse: Reuse,
) -> Result<(FanRoutes, MutexGuard<'a, Session>), String> {
    let me = {
        let s = inner.lock().await;
        snap.holds(&s)?;
        s.account
            .as_ref()
            .map(|a| a.account_id().to_string())
            .ok_or("locked")?
    };
    let mut fresh = false;
    loop {
        let client = &snap.client;
        let routes = match (fresh, reuse) {
            (true, _) | (false, Reuse::Never) => {
                client.fetch_fan_routes_fresh(peer_username, &me).await
            }
            (false, Reuse::IfUnchanged) => client.fetch_fan_routes(peer_username, &me).await,
            (false, Reuse::IfRecent) => client.fetch_receipt_routes(peer_username, &me).await,
        }
        .map_err(|e| e.to_string())?;
        let mut s = inner.lock().await;
        snap.holds(&s)?;
        if let Err(e) = routes.pin(&mut s.history) {
            // A reused answer older than the pin: ask the relay again (with the lock
            // released) before refusing anything.
            if routes.reused() && !fresh {
                fresh = true;
                continue;
            }
            return Err(e.to_string());
        }
        let account = s.account.as_ref().ok_or("locked")?;
        let missing = routes.missing(&snap.client, account, &s.history.self_device_id());
        if missing.is_empty() {
            return Ok((routes, s));
        }
        drop(s);
        let fetched = snap.client.fetch_device_bundles(&missing).await;
        let mut s = inner.lock().await;
        snap.holds(&s)?;
        let account = s.account.as_mut().ok_or("locked")?;
        if snap.client.install_device_sessions(account, &fetched) > 0 {
            s.persist()?;
        }
        // The pin may have moved while the bundles were fetched.
        match routes.pin(&mut s.history) {
            Ok(()) => return Ok((routes, s)),
            Err(_) if routes.reused() && !fresh => fresh = true,
            Err(e) => return Err(e.to_string()),
        }
    }
}
