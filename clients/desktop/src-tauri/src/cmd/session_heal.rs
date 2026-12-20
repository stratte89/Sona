//! The automatic half of the session repair (the manual one is `cmd::security`).

use crate::*;

/// Automatic half of the session repair, run before every 1:1 send.
///
/// If our recent sends to `peer` were never acknowledged we are almost certainly
/// encrypting into a session they can no longer open — invisible to us, and it never
/// recovers on its own (`ensure_device_session` reuses whatever already exists). Dropping
/// ours makes the message we are about to send a fresh handshake, which they bootstrap
/// automatically, so a broken conversation heals on the next thing the user types.
///
/// The decision is made entirely from LOCAL state and is rate-limited
/// ([`History::session_looks_dead`]), so nothing remote — a peer, or the relay — can
/// provoke a reset. That is deliberate: the obvious alternative (the receiver asking peers
/// to reset when it sees undecryptable traffic) is exploitable, because anyone can post
/// junk ciphertext into a mailbox and the resulting burst of requests would enumerate that
/// user's contacts. A false positive here costs exactly one extra handshake and loses
/// nothing — the peer keeps their existing sessions alongside the new one.
///
/// Best-effort: a failure must never block the send. The contact's roster is asked of the
/// relay with the session lock released (`off_lock`); dropping the sessions needs none.
pub(crate) async fn auto_reset_if_dead(inner: &Arc<Mutex<Session>>, username: &str, peer: &str) {
    let snap = {
        let s = inner.lock().await;
        if !s.history.session_looks_dead(peer, now_secs()) {
            return;
        }
        match cmd::off_lock::Snapshot::take(&s) {
            Ok(snap) => snap,
            Err(_) => return,
        }
    };
    // The live roster when the network allows; the pin alone otherwise.
    let fetched = snap.client.fetch_account_devices(username).await.ok();
    let mut s = inner.lock().await;
    // Locked, relinked or reset meanwhile: the send that follows sees to the first two.
    if snap.holds(&s).is_err() || !s.history.session_looks_dead(peer, now_secs()) {
        return;
    }
    let sess = &mut *s;
    let Some(account) = sess.account.as_mut() else {
        return;
    };
    snap.client.reset_sessions_fetched(
        account,
        &mut sess.history,
        username,
        peer,
        fetched.as_ref(),
    );
    sess.history.mark_session_reset(peer, now_secs());
    sess.history
        .record_system(peer, "Secure session reset automatically", now_secs());
    let _ = sess.persist();
}
