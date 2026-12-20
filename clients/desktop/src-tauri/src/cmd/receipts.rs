//! Read receipts: telling a peer's devices, and our own, that a conversation was read.

use crate::*;

/// The receipt logic itself, callable without a Tauri `State` — the mark-read
/// notification action (`notif_action`) goes through the exact same path as the UI.
pub(crate) async fn mark_seen_inner(
    inner: &Arc<Mutex<Session>>,
    username: String,
    peer: String,
) -> Result<(), String> {
    let (snap, ids) = {
        let mut s = inner.lock().await;
        if s.client.is_none() {
            return Err("not configured".into());
        }
        let ids = s.history.unseen_incoming_ids(peer.trim());
        if ids.is_empty() {
            return Ok(());
        }
        // Clear THIS device's unread state first and persist. The receipt to the sender is
        // best-effort (reaching every one of their devices may need the network); the local
        // badge must clear whether or not that send succeeds.
        s.history.mark_seen_receipted(peer.trim(), &ids);
        // Privacy: read receipts off ⇒ send NOTHING over the wire (no send-then-hide).
        if !s.prefs.send_receipts {
            return s.persist();
        }
        s.persist()?;
        (cmd::off_lock::Snapshot::take(&s)?, ids)
    };
    let contact = contact_for(username.trim(), peer.trim());
    // Fan the "seen" receipt to EVERY one of the SENDER's devices (roster-resolved),
    // plus a self-sync to our own devices. The old gate keyed this on OUR account being
    // multi-device — so a single-device reader sent a lone receipt to just the one
    // sender device it happened to hear from, and the sender's OTHER devices (e.g. a
    // phone that only self-synced the outgoing copy) sat on one tick forever. What
    // actually decides fan-out is whether the SENDER is multi-device, which the fan-out
    // resolves. If that resolve fails (offline / stale roster) fall back to a single
    // receipt over the live session, so it still reaches the device we have a session
    // with instead of failing the whole call. The rosters are asked of the relay with the
    // session lock released (`off_lock`).
    let reuse = client_core::Reuse::IfRecent;
    let (routes, mut s) =
        match cmd::off_lock::fan_routes(inner, &snap, &contact.username, reuse).await {
            Ok((routes, s)) => (Ok(routes), s),
            Err(e) => (Err(e), inner.lock().await),
        };
    let client = snap.client.clone();
    let mut queued_own = false;
    let envelopes = {
        snap.holds(&s)?;
        if !s.prefs.send_receipts {
            return Ok(()); // turned off meanwhile: nothing goes out
        }
        let sess = &mut *s;
        let account = sess.account.as_mut().ok_or("locked")?;
        let fanned = routes.and_then(|routes| {
            client
                .prepare_receipt_fanout_routed(
                    &routes,
                    account,
                    &mut sess.history,
                    &contact,
                    ids.clone(),
                )
                .map_err(|e| e.to_string())
        });
        let envelopes = match fanned {
            Ok(Some(fan)) => {
                // Our own devices' copies in the order sealed: behind anything the outbox
                // still holds for them (a sent message's copy waiting out its jitter), never
                // around it — see `Client::own_copies_in_order`.
                let (own, queued) = client.own_copies_in_order(&mut sess.history, fan.deferred, 0);
                queued_own = !queued.is_empty();
                let mut all = fan.immediate;
                all.extend(own);
                all
            }
            Ok(None) => Vec::new(),
            Err(_) => client
                .prepare_receipt(account, &contact, ids.clone(), true)
                .map_err(|e| e.to_string())?
                .into_iter()
                .collect(),
        };
        // The ratchet advanced while encrypting — persist before hitting the network.
        sess.persist()?;
        envelopes
    };
    drop(s);
    let posted = client.post_envelopes_patient(&envelopes).await;
    if queued_own {
        spawn_outbox_drain(inner.clone(), client.clone(), 0);
    }
    posted.map_err(|e| e.to_string())
}
