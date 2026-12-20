//! A member who presses the group's call button while a call of the group runs that their
//! device knows nothing of — its app restarted more than about a minute ago, or it was offline
//! through everything — gets into that call instead of ringing a second one.
//!
//! What a device knows of a call it is not in is memory only (`group_seen`), so such a device
//! starts a new call, and every member in the running one is busy: through 0.1.70 they
//! answered `Busy`, and the ring ended "No one answered". Now, with nothing new on the wire:
//!
//! * **A member in the running call** that is rung by a new call of the same group, by the
//!   member who placed it, still answers `Busy` (a ringer on 0.1.70 reads exactly what it
//!   always did) and also tells the ringer where the call is: it brings the ringer into the
//!   running call as it brings back a member whose leg dropped (`group_recover`) — a room of
//!   its own, offered `resume` and sat in, when it owns the pair; "I am here" when the ringer
//!   does. Only while it is in that call with someone (a pair heard): a device ringing a call
//!   alone never redirects anybody, so two members pressing call at the same moment with no
//!   call running still get what they always got.
//! * **The ringer** reads that offer as any device outside a call reads one (the sender is in
//!   it: `group_seen::offer_seen`). If it is ringing, as the ring's coordinator, a call of that
//!   group that nobody else is in yet, it moves: its ring is cancelled (the coordinator's
//!   terminal — every device it rang stops ringing), and it gets into the running call the way
//!   the call button does once it knows of one (`group_rejoin`). A ring someone already
//!   joined stays as it is.
//!
//! A ringer on 0.1.70 does not move; it is left believing the call runs, so once its own ring
//! is over the group's call button offers "Join call" — which today it never did. Members on
//! 0.1.70 in the running call answer `Busy` only, and the ring goes on as it always did.

use std::time::Duration;

use super::auth::local_group_coordinator;
use super::group_recover::{register, run_member_paced, run_owner, Pair};
use crate::*;

/// How long the ringer waits for its own ring to be up (its start still under way: the audio,
/// on Android perhaps the microphone prompt) before it gives up moving it.
const START_WAIT: Duration = Duration::from_secs(15);
/// How often it looks meanwhile.
const LOOK: Duration = Duration::from_millis(100);

/// A ring of a call this device is not in, as the offer handler verified it.
pub(crate) struct Ring<'a> {
    pub(crate) group_id: &'a str,
    pub(crate) call_instance: &'a str,
    /// The device that sent the offer, and the member it belongs to.
    pub(crate) sender_key: &'a str,
    pub(crate) sender_device: &'a str,
    pub(crate) username: &'a str,
    /// The ring's coordinator, as the offer names it.
    pub(crate) coordinator_key: &'a str,
    pub(crate) coordinator_device: &'a str,
}

/// The offer handler's busy reply has gone to a ring of another call: if we are in a call of
/// the same group with someone, and the offer is the ring itself — from the member who placed
/// it — bring that member into our call. Under the session lock; the rounds run in tasks.
pub(crate) fn redirect(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    s: &mut Session,
    ring: &Ring<'_>,
) {
    // Only the ringer can act on it (`follow_if_ringing`): a member joining that ring late is
    // told nothing — it learns of our call from the ringer's way in, if the ringer moves.
    if ring.sender_key != ring.coordinator_key || ring.sender_device != ring.coordinator_device {
        return;
    }
    if s.history.peer_blocked(ring.sender_key) || !is_current(s, client) {
        return;
    }
    let Some(gc) = s.group_call.as_mut().filter(|g| {
        g.group_id == ring.group_id
            && g.call_instance != ring.call_instance
            && g.my_key != ring.sender_key
            && g.recover_cadence.redirect
    }) else {
        return;
    };
    // In it with someone: a call of the group is running here, not merely ringing.
    if gc.connected.lock().unwrap().is_empty() {
        return;
    }
    // Calling the group is asking to be in its call: not a member who left it any more, and
    // whatever was spent bringing them back before (their app stopped, say) is whole again.
    gc.departed.remove(ring.username);
    gc.reoffer_attempts.remove(ring.username);
    // Already being brought back (its leg dropped when its app stopped, say): now, not at the
    // next round's turn.
    if let Some(recovery) = gc.recovering.get(ring.sender_key) {
        recovery.asked(Duration::ZERO);
        crate::diag!(
            "[group] {} rang a new call of the group while this one runs: its way in again now",
            ring.username
        );
        return;
    }
    let Some(recovery) = register(gc, ring.sender_key) else {
        return;
    };
    let we_own = gc.my_key.as_str() < ring.sender_key;
    let pair = Pair {
        inner: inner.clone(),
        client: client.clone(),
        call_instance: gc.call_instance.clone(),
        install: gc.install,
        peer_key: ring.sender_key.to_string(),
        username: ring.username.to_string(),
    };
    crate::diag!(
        "[group] {} rang a new call of the group while this one runs: showing them in ({})",
        ring.username,
        if we_own {
            "a room of ours"
        } else {
            "we are here"
        }
    );
    if we_own {
        eng().spawn(run_owner(pair, recovery, None));
    } else {
        eng().spawn(run_member_paced(pair, recovery, vec![Duration::ZERO]));
    }
}

/// A `resume` offer for a call of `group_id` this device is not in has just been noted
/// (`group_seen::offer_seen`; the handler verified its sender, the group and the call's
/// coordinator). If this device is ringing a call of that group it placed itself, that ring
/// moves into the running call — once its start is through, and if nobody is in it yet.
pub(crate) fn follow_if_ringing(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    s: &Session,
    group_id: &str,
) {
    let Some(running) = s
        .group_seen
        .get(group_id)
        .map(|seen| seen.call_instance.clone())
    else {
        return;
    };
    let Some(ours) = own_ring(s, group_id, &running) else {
        return;
    };
    crate::diag!(
        "[group] a member says call {} of this group runs: our ring {} moves into it",
        running.chars().take(8).collect::<String>(),
        ours.chars().take(8).collect::<String>()
    );
    eng().spawn(follow(
        inner.clone(),
        client.clone(),
        group_id.to_string(),
        ours,
    ));
}

/// The call of `group_id` this device rings as its coordinator — installed or still being
/// started — other than `running`. Never a call we came back to (it ran without us).
fn own_ring(s: &Session, group_id: &str, running: &str) -> Option<String> {
    if let Some(gc) = s.group_call.as_ref().filter(|g| {
        g.group_id == group_id
            && g.call_instance != running
            && g.rejoin.is_none()
            && g.recover_cadence.redirect
            && local_group_coordinator(s, &g.coordinator)
    }) {
        return Some(gc.call_instance.clone());
    }
    s.group_starting
        .as_ref()
        .filter(|start| start.group_id == group_id && start.call_instance != running)
        .map(|start| start.call_instance.clone())
}

/// Where our ring `ours` stands for a move.
enum Standing {
    /// Its start is still under way (offers, audio): look again shortly.
    Starting,
    /// Up, and nobody but us in it, while the running call is still believed: move.
    Alone,
    /// Stays as it is (and why): hung up or ended, someone is in it, its ring is over, or the
    /// running call is no longer believed.
    Stays(&'static str),
}

fn standing(s: &Session, group_id: &str, ours: &str) -> Standing {
    if s.group_starting
        .as_ref()
        .is_some_and(|start| start.call_instance == ours)
    {
        return Standing::Starting;
    }
    let Some(gc) = s.group_call.as_ref().filter(|g| g.call_instance == ours) else {
        return Standing::Stays("our ring ended");
    };
    // The start holds the account's call slot until it has returned: the move takes it next.
    if s.call_setup {
        return Standing::Starting;
    }
    if s.group_seen
        .get(group_id)
        .is_none_or(|seen| seen.call_instance == ours || s.group_seen.is_over(&seen.call_instance))
    {
        return Standing::Stays("the running call is no longer believed");
    }
    if gc.deadline.ring_expires_at < now_secs() {
        return Standing::Stays("our ring is over");
    }
    if super::group_leave::others_in(&s.history, gc) {
        return Standing::Stays("someone is in it");
    }
    Standing::Alone
}

/// Move our ring `ours` of `group_id` into the call of the group that runs: wait for its start,
/// cancel it, and get into the running call as the call button would.
async fn follow(inner: Arc<Mutex<Session>>, client: Arc<Client>, group_id: String, ours: String) {
    let deadline = tokio::time::Instant::now() + START_WAIT;
    let slot = loop {
        {
            let mut s = inner.lock().await;
            match standing(&s, &group_id, &ours) {
                Standing::Starting => {}
                Standing::Alone => break leave_ring(&inner, &client, &mut s, &ours),
                Standing::Stays(why) => {
                    crate::diag!("[group] our ring stays: {why}");
                    return;
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            crate::diag!("[group] our ring stays: its start did not come up in time");
            return;
        }
        tokio::time::sleep(LOOK).await;
    };
    let Some(slot) = slot else {
        return;
    };
    if cfg!(test) {
        // The rest is the call button's own path (`group_call_start_inner`), which opens the
        // audio: the tests play it with the rejoin they run against.
        moved::record(&group_id);
        slot.release().await;
        return;
    }
    // What the button does: the running call it believes in (or, gone by now, a fresh one).
    let joined = super::group::group_call_start_inner(&inner, &group_id).await;
    slot.release().await;
    if let Err(error) = joined {
        eng().emit(
            "group_call",
            serde_json::json!({ "kind": "ended", "error": error }),
        );
    }
}

/// Cancel our ring `ours` (installed, nobody else in it) for everyone it rang, without a word
/// in the chat — the call this device is about to be in is the one it will record — and take
/// the account's call slot for the way into the running call. The page is told at once that
/// we are joining. Under the session lock.
fn leave_ring(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    s: &mut Session,
    ours: &str,
) -> Option<CallSlot> {
    let gc = s.group_call.take_if(|g| g.call_instance == ours)?;
    super::group_end::log_group_end(
        &gc,
        "a call of the group runs that we did not know of: our ring moves into it",
    );
    let _ = gc.stop.send(true);
    gc.media.end_capture();
    eng().end_system_call(&gc.ring_handle, telecom::cause::LOCAL);
    let reason = client_core::callstate::CallTerminalReason::CallerCancelled;
    if is_current(s, client) {
        super::group_control::send_group_call_terminal_everywhere(
            client,
            s,
            &gc.group_id,
            &gc.call_instance,
            &gc.ring_id,
            &gc.coordinator,
            reason,
        );
    }
    let _ = record_call_terminal(s, &gc.call_instance, &gc.ring_id, reason);
    super::group_seen::over(s, &gc.call_instance);
    let _ = s.persist();
    eng().emit(
        "group_call",
        serde_json::json!({
            "kind": "outgoing",
            "group_id": gc.group_id,
            "name": gc.group_name,
            "rejoin": true,
        }),
    );
    let slot = CallSlot::reserve_locked(inner, s);
    if slot.is_none() {
        crate::diag!("[group] our ring was cancelled, but the account is busy: not moving");
        eng().emit(
            "group_call",
            serde_json::json!({ "kind": "ended", "error": "Couldn't get into the call" }),
        );
    }
    slot
}

/// Moves that reached the call button's path, for the tests (which play that path).
pub(crate) mod moved {
    use std::sync::Mutex;

    static MOVED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    pub(crate) fn record(group_id: &str) {
        if cfg!(test) {
            MOVED.lock().unwrap().push(group_id.to_string());
        }
    }

    /// Whether a ring of `group_id` moved (taken: the next look says no again).
    #[cfg(test)]
    pub(crate) fn take(group_id: &str) -> bool {
        let mut moved = MOVED.lock().unwrap();
        let before = moved.len();
        moved.retain(|g| g != group_id);
        moved.len() != before
    }
}
