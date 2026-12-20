//! The re-dialling end of a dropped 1:1 call's resume: the pair's owner offers the peer a
//! fresh room, and keeps offering it until the call is back or its window closes.
//!
//! It used to post its offer once and give up the moment that post failed — "relay
//! unreachable" — so any outage still going on when the drop was noticed ended the call
//! there, while the other end showed "reconnecting…" for its own window and then ended
//! too. Now a post that fails is retried (quickly at first, then every few seconds), and
//! one that is through is posted again every [`REOFFER_EVERY`] while the peer has not
//! joined: the peer may be on a network that is still down, and a resume offer is only good
//! for a minute (`CALL_SIGNAL_TTL_SECS`) — a copy has to be fresh when it gets there. A
//! peer from before 0.1.69 also notices a drop late (up to 30 s on QUIC) and ignores an
//! offer that arrives before it has; it waits fifteen seconds after, and ten is inside that.
//!
//! Every copy names the same room, key and offer: whichever reaches the peer first is the
//! one it joins, and the rest are duplicates it already has. A room that has been joined
//! and did not bring the call back is not offered again — the next offer is a fresh room,
//! and the other end leaves a resume room it is waiting in for a newer offer of the same
//! drop (`call/signal.rs`).

use std::time::Duration;

use crate::*;

/// Between failed posts: quick at first — a relay restart is over in seconds — then every
/// few seconds for the rest of the window (a refused post costs the relay nothing).
const RETRY_SECS: [u64; 3] = [1, 2, 3];
/// While the peer has not joined, the offer goes again this often (see the module docs).
const REOFFER_EVERY: Duration = Duration::from_secs(10);
/// One post may take this long: the shared HTTP client has no timeout of its own, and on a
/// network that drops everything a post never returns.
const POST_TIMEOUT: Duration = Duration::from_secs(8);
/// While an offer is out, whether the resume is still on is looked at this often: a hang-up
/// ends it at once, not when the post gives up.
const STILL_ON_EVERY: Duration = Duration::from_millis(100);

/// The dropped call, as the owner offers its resume.
struct Owner {
    old_call_id: String,
    call_instance_id: String,
    ring_handle: String,
    peer_username: String,
    peer_key: String,
    peer_device_key: String,
    peer_reply_to_mailbox: String,
    peer_media2: bool,
    deadline: tokio::time::Instant,
}

/// One offer's room, key and id, and the times of the copy last sealed.
struct Offer {
    ticket: client_core::call::CallTicket,
    offer_id: String,
    created_at: u64,
    expires_at: u64,
}

/// Drive the resume of the drop of `old_call_id` from the owner's end — after
/// [`RECONNECT_GRACE_MS`], long enough for a deliberate terminal control to land and cancel
/// everything. A no-op on the end that is not the owner: it waits for the offer.
pub(super) async fn reoffer(inner: Arc<Mutex<Session>>, client: Arc<Client>, old_call_id: String) {
    tokio::time::sleep(Duration::from_millis(RECONNECT_GRACE_MS)).await;
    let owner = {
        let s = inner.lock().await;
        let Some(rc) = s
            .reconnect
            .as_ref()
            .filter(|r| r.old_call_id == old_call_id)
        else {
            return; // the peer's terminal landed — it was a hangup, already ended
        };
        let Some(my_key) = s.account.as_ref().map(|a| a.ratchet_ref().identity_key()) else {
            return; // locked meanwhile
        };
        if my_key.as_str() >= rc.peer_device_key.as_str() {
            return; // the peer owns the pair — they re-offer, we wait
        }
        Owner {
            old_call_id: rc.old_call_id.clone(),
            call_instance_id: rc.call_instance_id.clone(),
            // The system call never ended — a silent resume keeps its handle.
            ring_handle: rc.ring_handle.clone(),
            peer_username: rc.peer_username.clone(),
            peer_key: rc.peer_key.clone(),
            peer_device_key: rc.peer_device_key.clone(),
            peer_reply_to_mailbox: rc.peer_reply_to_mailbox.clone(),
            peer_media2: rc.peer_media2,
            deadline: rc.deadline,
        }
    };
    let mut offer = Offer {
        ticket: client_core::call::CallTicket::mint(),
        offer_id: client_core::callstate::random_call_id(),
        created_at: 0,
        expires_at: 0,
    };
    let mut failed = 0usize;
    let mut posted_ever = false;
    // Whether the room of `offer` has been joined. Once it has, it is never offered again:
    // a session in it may have been paired — and have sealed frames under its key — and a
    // call key is never used twice.
    let mut joined = false;
    while tokio::time::Instant::now() < owner.deadline {
        // Sealed fresh each time, under the lock, and only while this drop's resume is
        // still what the call is: not after a hang-up, a terminal, the vault locking, the
        // resume connecting, or a newer drop.
        let (offers, waiting) = {
            let mut s = inner.lock().await;
            let Some(waiting) = resume_on(&s, &owner.old_call_id) else {
                return;
            };
            // Back to waiting after a join: the room it joined did not bring the call back
            // (could not be joined, or ended before the peer was heard). A fresh one.
            if waiting && joined {
                offer = Offer {
                    ticket: client_core::call::CallTicket::mint(),
                    offer_id: client_core::callstate::random_call_id(),
                    created_at: 0,
                    expires_at: 0,
                };
                joined = false;
            }
            let Some(offers) = seal(&client, &mut s, &owner, &mut offer) else {
                return;
            };
            let _ = s.persist();
            (offers, waiting)
        };
        // A resume is a fresh ring's worth of network: posted with the session lock released.
        let began = tokio::time::Instant::now();
        // An offer that may still be on its way when the call ends here is not waited out:
        // nothing more goes after it, and the end's terminal is already queued to follow
        // it (the other end takes a terminal for this call as final, whichever lands first).
        let posted = tokio::select! {
            () = resume_over(&inner, &owner.old_call_id) => {
                crate::diag!("[call] the call ended here: its resume offer in flight is abandoned");
                return;
            }
            results = tokio::time::timeout(POST_TIMEOUT, client.post_envelopes_concurrent(&offers)) => {
                results.is_ok_and(|results| results.iter().any(Result::is_ok))
            }
        };
        if posted {
            if !posted_ever || failed > 0 {
                crate::diag!("[call] resume offer through (after {failed} failed post(s))");
            }
            posted_ever = true;
            failed = 0;
        } else {
            if failed == 0 {
                crate::diag!("[call] resume offer not through (relay unreachable): retrying");
            }
            failed += 1;
        }
        if posted && waiting {
            join(&inner, &client, &owner, &offer).await;
            joined = true;
        }
        // (The pause is counted from when the attempt began: a post that waited out its
        // timeout on a dead network has waited long enough, and the next goes at once — the
        // path may be back by now, and the one in flight when it came back may have timed out
        // only just.)
        let pause = if posted {
            REOFFER_EVERY
        } else {
            Duration::from_secs(RETRY_SECS[(failed - 1).min(RETRY_SECS.len() - 1)])
                .saturating_sub(began.elapsed())
        };
        let left = owner
            .deadline
            .saturating_duration_since(tokio::time::Instant::now());
        let until = tokio::time::Instant::now() + pause.min(left);
        // A joined room that did not bring the call back is offered anew at once, not at
        // the next re-post.
        while tokio::time::Instant::now() < until {
            tokio::time::sleep(
                Duration::from_secs(1)
                    .min(until.saturating_duration_since(tokio::time::Instant::now())),
            )
            .await;
            match resume_on(&*inner.lock().await, &owner.old_call_id) {
                None => return,
                Some(back) if joined && back => break,
                Some(_) => {}
            }
        }
    }
}

/// Whether the drop of `old_call_id` is still being resumed here — `Some(true)` waiting for
/// it, `Some(false)` in (or joining) a room of it — or not: a hang-up, the peer's terminal,
/// the vault locking, the window closing, or the call back ended it.
fn resume_on(s: &Session, old_call_id: &str) -> Option<bool> {
    let waiting = s
        .reconnect
        .as_ref()
        .is_some_and(|r| r.old_call_id == old_call_id);
    let in_room = s
        .resuming
        .as_ref()
        .is_some_and(|r| r.rc.old_call_id == old_call_id)
        || s.call
            .as_ref()
            .and_then(CallCtl::unjoined_resume)
            .is_some_and(|r| r.old_call_id == old_call_id);
    (waiting || in_room).then_some(waiting)
}

/// Until the resume of the drop of `old_call_id` is over here.
async fn resume_over(inner: &Arc<Mutex<Session>>, old_call_id: &str) {
    loop {
        tokio::time::sleep(STILL_ON_EVERY).await;
        if resume_on(&*inner.lock().await, old_call_id).is_none() {
            return;
        }
    }
}

/// Seal a copy of the resume offer, with fresh times, for the peer's in-call device (and,
/// multi-device, its siblings, as every offer goes).
fn seal(
    client: &Arc<Client>,
    s: &mut Session,
    owner: &Owner,
    offer: &mut Offer,
) -> Option<Vec<client_core::Envelope>> {
    let created_at = now_secs();
    let ring_expires_at = created_at.saturating_add(client_core::callstate::CALL_RING_TIMEOUT_SECS);
    let expires_at = created_at.saturating_add(client_core::callstate::CALL_SIGNAL_TTL_SECS);
    let caller_device_id = s.history.self_device_id();
    let contact = contact_for(&owner.peer_username, &owner.peer_key);
    let multi = s.multi_device;
    let sess = &mut *s;
    let account = sess.account.as_mut()?;
    let primary = client
        .prepare_call_offer_v2(
            account,
            &contact,
            &owner.call_instance_id,
            &offer.offer_id,
            &offer.ticket.call_id,
            &offer.ticket.key_b64,
            created_at,
            ring_expires_at,
            expires_at,
            &caller_device_id,
            &owner.old_call_id,
        )
        .ok()?;
    let mut offers = vec![primary];
    if multi {
        if let Ok(mut extras) = client.extra_call_offer_envelopes_v2(
            account,
            &sess.history,
            &contact,
            &owner.call_instance_id,
            &offer.offer_id,
            &offer.ticket.call_id,
            &offer.ticket.key_b64,
            created_at,
            ring_expires_at,
            expires_at,
            &caller_device_id,
            &owner.old_call_id,
        ) {
            offers.append(&mut extras);
        }
    }
    offer.created_at = created_at;
    offer.expires_at = expires_at;
    Some(offers)
}

/// The offer is through: move the call to joining its room, and join it — in a task of its
/// own, so that the offer goes on being posted while the room is joined and waited in.
async fn join(inner: &Arc<Mutex<Session>>, client: &Arc<Client>, owner: &Owner, offer: &Offer) {
    let (toggles, deadline) = {
        let mut s = inner.lock().await;
        let Some(rc) = s.reconnect.take_if(|r| r.old_call_id == owner.old_call_id) else {
            return; // the peer's terminal landed while the offer was in flight
        };
        let _ = s.calls().registry.receive_resume(
            &owner.call_instance_id,
            &offer.offer_id,
            offer.created_at,
            offer.expires_at,
            now_secs(),
        );
        let deadline = rc.deadline;
        // Resume in flight: the call moves on to joining the fresh room, where the resumed
        // session will take it over.
        (begin_resume(&mut s, rc, &offer.ticket.call_id), deadline)
    };
    let (inner, client) = (inner.clone(), client.clone());
    let call_id = offer.ticket.call_id.clone();
    let key_b64 = offer.ticket.key_b64.clone();
    let offer_id = offer.offer_id.clone();
    let (call_instance_id, ring_handle) =
        (owner.call_instance_id.clone(), owner.ring_handle.clone());
    let (peer_username, peer_key) = (owner.peer_username.clone(), owner.peer_key.clone());
    let peer_device_key = owner.peer_device_key.clone();
    let peer_reply_to_mailbox = owner.peer_reply_to_mailbox.clone();
    let peer_media2 = owner.peer_media2;
    eng().spawn(async move {
        let joined = spawn_call(
            &inner,
            &client,
            call_instance_id,
            offer_id,
            ring_handle,
            call_id.clone(),
            key_b64,
            peer_username,
            peer_key,
            peer_reply_to_mailbox,
            true,
            peer_media2,
            1,
            Setup::Resume(toggles, deadline),
        )
        .await;
        let mut s = inner.lock().await;
        if joined.is_err() {
            resume_did_not_join(&client, &mut s, &call_id);
            return;
        }
        // The resumed session runs on the dropped call's clock (`spawn_call`), so the chip
        // spans the whole call. The offer targets the exact device that owned the connected
        // leg, while `peer_key` remains the conversation key.
        if let Some(c) = s.call.as_mut().filter(|c| c.call_id == call_id) {
            c.peer_device_key = peer_device_key;
        }
    });
}
