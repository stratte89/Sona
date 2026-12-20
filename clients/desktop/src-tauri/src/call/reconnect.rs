//! Silently resuming a 1:1 call whose media leg dropped, and giving up on one that cannot
//! be resumed.
//!
//! A dropped call is not an ended call. The pair's **owner** — the lexicographically smaller
//! identity key, the same rule the group legs use — mints a fresh room and key (a call key is
//! never reused) and offers it as a `resume_of` the old one; the peer's in-call device accepts
//! it silently, so nothing rings and the user sees "reconnecting…" rather than a call that
//! vanished.
//!
//! **One window per drop** ([`crate::state::resume_window`]: two minutes, forty seconds with
//! a peer from before 0.1.69), from the moment the drop is noticed, and on both ends the
//! same: both notice a dead path within a second of each other. Inside it nothing is final —
//! the owner re-offers until an offer is through and goes on offering while the peer has not
//! joined ([`super::resume_offer`]); a resume whose room could not be joined, or whose
//! session ended before the peer came, goes back to waiting. When it closes, both ends end
//! the call — "connection lost" — and each tells the other, which settles it at once if the
//! network is back by then. A hang-up, Telecom's End or hold, or the vault locking wins at
//! any moment, as before: everything here takes the call from where it waits, and what
//! finds it gone stands down. [`super::engine`] owns bringing a call up in the first place.

use crate::*;

/// A connected call's media leg dropped (its state is in `s.reconnect`, with `deadline`):
/// resume it — the owner re-offers through the window — and end it when the window closes.
pub(crate) fn start_call_reconnect(
    inner: Arc<Mutex<Session>>,
    client: Arc<Client>,
    old_call_id: String,
    deadline: tokio::time::Instant,
) {
    crate::diag!(
        "[call] media leg dropped: resuming the call for up to {} s",
        deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .as_secs()
    );
    // The offer the owner sends, or the one we wait for, comes over the delivery socket.
    crate::delivery_link::call_dropped(deadline);
    eng().spawn(announce_reconnecting(inner.clone(), old_call_id.clone()));
    eng().spawn(super::resume_offer::reoffer(
        inner.clone(),
        client.clone(),
        old_call_id.clone(),
    ));
    eng().spawn(async move {
        tokio::time::sleep_until(deadline).await;
        expire_resume(&client, &mut *inner.lock().await, &old_call_id);
    });
}

/// "reconnecting…", once [`RECONNECT_GRACE_MS`] is over and the drop of `old_call_id` is still
/// being resumed. An ordinary hang-up closes the room first and its terminal lands within the
/// grace (41 ms in the rig): the page used to be told "reconnecting" the moment the room
/// closed and "ended" a moment later, so every ordinary end could flash "reconnecting…" before
/// "call ended". (The peer's tiles still come down at once: they went with the room.)
pub(crate) async fn announce_reconnecting(inner: Arc<Mutex<Session>>, old_call_id: String) {
    tokio::time::sleep(std::time::Duration::from_millis(RECONNECT_GRACE_MS)).await;
    let s = inner.lock().await;
    let resuming = s
        .reconnect
        .as_ref()
        .filter(|r| r.old_call_id == old_call_id)
        .or_else(|| {
            s.resuming
                .as_ref()
                .map(|r| &r.rc)
                .filter(|rc| rc.old_call_id == old_call_id)
        });
    let username = match resuming {
        Some(rc) => rc.peer_username.clone(),
        None => match s.call.as_ref().filter(|c| {
            c.unjoined_resume()
                .is_some_and(|r| r.old_call_id == old_call_id)
        }) {
            Some(call) => call.peer_username.clone(),
            None => return, // ended — or back — within the grace
        },
    };
    eng().emit(
        "call",
        serde_json::json!({ "kind": "reconnecting", "username": username }),
    );
}

/// The call-ended event. `lost`: the call ended because its connection could not be got
/// back, which both ends say in the same words when a resume window closes.
pub(crate) fn ended_event(lost: bool) -> serde_json::Value {
    if lost {
        serde_json::json!({ "kind": "ended", "reason": "connection_lost" })
    } else {
        serde_json::json!({ "kind": "ended" })
    }
}

/// The resume of the drop of `old_call_id`, waiting for its offer or joining its room —
/// taken, ending it here.
fn take_resume(s: &mut Session, old_call_id: &str) -> Option<PendingReconnect> {
    s.reconnect
        .take_if(|r| r.old_call_id == old_call_id)
        .or_else(|| {
            s.resuming
                .take_if(|r| r.rc.old_call_id == old_call_id)
                .map(|r| r.rc)
        })
}

/// The window of the drop of `old_call_id` closed: end whatever is left of its resume —
/// waiting for an offer, joining a room, or in a room the peer never came to — and tell the
/// peer, in case the network is back and it has not noticed yet. `false` if nothing was
/// left: it connected, or something else ended it first.
pub(crate) fn expire_resume(client: &Arc<Client>, s: &mut Session, old_call_id: &str) -> bool {
    let rc = match take_resume(s, old_call_id) {
        Some(rc) => {
            end_resume(s, &rc, telecom::cause::ERROR, true);
            rc
        }
        None => {
            let Some(call) = s.call.take_if(|c| {
                c.unjoined_resume()
                    .is_some_and(|r| r.old_call_id == old_call_id)
            }) else {
                return false;
            };
            end_unjoined_resume(s, call)
        }
    };
    crate::diag!("[call] resume window closed: the call is over (connection lost)");
    tell_peer_resume_failed(client, s, &rc);
    true
}

/// End a resumed session the peer never joined, as its window closes; the dropped call's
/// state, for telling the peer.
pub(crate) fn end_unjoined_resume(s: &mut Session, call: CallCtl) -> PendingReconnect {
    let of = call.unjoined_resume().cloned().expect("an unjoined resume");
    let _ = call.stop.send(true);
    let rc = PendingReconnect::again(&call, &of);
    end_resume(s, &rc, telecom::cause::ERROR, true);
    rc
}

/// Give up on a dropped leg's silent resume: drop the state that is holding the system call
/// open, end that system call, and tell the user the call is over.
///
/// **A-17.** A *connected* call deliberately keeps its system call up across the resume —
/// the media pump's `PeerLeft | Ended` arm ends it only in the `else` branch, because a
/// resume is meant to be seamless — so every path that abandons the resume is the path that
/// owes the ending. Without it Telecom keeps a call the shell has forgotten: on Android the
/// ongoing-call chip stays, audio focus is never released, `telecomOwnsRoute` stays set so
/// the *next* call's routing is wedged, and the next `addCall` meets an occupied slot, so
/// the next call never rings. A dropped mobile leg is the ordinary way to get here.
///
/// The handle comes out of the state being removed, and that removal is also the proof that
/// this device is the one giving up: the resumed session reuses the same `ring_handle`, so
/// ending one captured before the resume would disconnect a live call. Everything is in one
/// function so a give-up path added later cannot do half of it. (What the window closing
/// does, minus telling the peer: [`expire_resume`] is the path the app takes.)
#[cfg(test)]
pub(crate) fn give_up_reconnect(s: &mut Session, old_call_id: &str, cause: i32) -> bool {
    // Waiting for the resume, or still joining it when the window runs out: the window is
    // for the whole of getting the call back, and a join that has not finished by then is
    // not going to be the call (the session coming up finds it gone and stands down).
    let Some(rc) = take_resume(s, old_call_id) else {
        return false; // the peer's terminal already landed, or the resume is installed
    };
    end_resume(s, &rc, cause, true);
    true
}

/// The ending every give-up owes (A-17): the system call, the chip, the page.
fn end_resume(s: &mut Session, rc: &PendingReconnect, cause: i32, lost: bool) {
    eng().end_system_call(&rc.ring_handle, cause);
    log_call_end(s, &rc.peer_key, rc.caller, &rc.clock);
    eng().emit("call", ended_event(lost));
}

/// Move a dropped call from waiting for its resume to joining it, in one step under the
/// session lock — there is no moment in which it is neither, so a button pressed between
/// the drop and the resumed session always lands, and the account stays busy throughout.
/// Returns the toggles the resumed session is to run with.
pub(crate) fn begin_resume(
    s: &mut Session,
    rc: PendingReconnect,
    call_id: &str,
) -> client_core::media::MediaToggles {
    let toggles = rc.media.resumed_toggles();
    s.resuming = Some(Resuming {
        rc,
        call_id: call_id.to_string(),
    });
    toggles
}

/// The resumed session in room `call_id` is up: the call, for it to install — its
/// switches (to go with the session's toggles) and the exact peer device. `None` if the
/// resume was ended while it joined — whatever took it (a hang-up, the peer's terminal, the
/// window running out, the vault locking) ended the call, and the session must not be
/// installed.
pub(crate) fn finish_resume(s: &mut Session, call_id: &str) -> Option<Resuming> {
    s.resuming.take_if(|r| r.call_id == call_id)
}

/// The resumed session in room `call_id` did not come up (the join or the audio devices
/// gave out). Inside the window that is one attempt: the call goes back to waiting for its
/// resume, the owner offers again and the other end takes the next offer (nothing of the
/// room's key was used — a session is spawned only once both are up). Past it, the call is
/// over: **A-17**, whoever takes the resume owes the ending, and taking it is the proof
/// that nothing else already did; the peer is told.
pub(crate) fn resume_did_not_join(client: &Arc<Client>, s: &mut Session, call_id: &str) {
    // `None`: a hang-up, a terminal, the window or a lock got there first, and ended it.
    let Some(r) = s.resuming.take_if(|r| r.call_id == call_id) else {
        return;
    };
    if tokio::time::Instant::now() < r.rc.deadline && s.account.is_some() {
        crate::diag!("[call] resume room could not be joined: trying again within the window");
        s.reconnect = Some(r.rc);
        return;
    }
    end_resume(s, &r.rc, telecom::cause::ERROR, true);
    tell_peer_resume_failed(client, s, &r.rc);
}

/// The resumed session in room `call_id` did not come up. **A-17**: whoever takes the
/// resume owes the ending — the system call (the same handle the connected call had), the
/// chip, the page — and taking it is the proof that nothing else already did. So is the
/// call's capture: its switches go with it.
///
/// Returns the call it ended, for the caller to tell the peer (see [`tell_peer_resume_failed`]).
/// ([`resume_did_not_join`] is the path the app takes: inside the window it waits again.)
#[cfg(test)]
pub(crate) fn give_up_resume(
    s: &mut Session,
    call_id: &str,
    cause: i32,
) -> Option<PendingReconnect> {
    // `None`: a hang-up, a terminal, the window or a lock got there first, and ended it.
    let r = s.resuming.take_if(|r| r.call_id == call_id)?;
    end_resume(s, &r.rc, cause, true);
    Some(r.rc)
}

/// This device gave up on resuming the call: say so to the peer, whose own resume is
/// otherwise left waiting until its window runs out.
pub(crate) fn tell_peer_resume_failed(
    client: &Arc<Client>,
    s: &mut Session,
    rc: &PendingReconnect,
) {
    let reason = client_core::callstate::CallTerminalReason::TransportError;
    tell_peer(client, s, &EndedCall::of_reconnect(rc), reason);
    let _ = s.persist();
}

/// How often a call ended here while it was being resumed is told to the peer afresh, while
/// the last telling has not got out: inside the minute a peer accepts a terminal for
/// (`CALL_SIGNAL_TTL_SECS`).
pub(crate) const RETELL_EVERY: std::time::Duration = std::time::Duration::from_secs(45);

/// A call ended here, as its peer is told: who, routed how, and the offer they know.
pub(crate) struct EndedCall {
    caller: bool,
    peer_username: String,
    peer_key: String,
    peer_device_key: String,
    peer_reply_to_mailbox: String,
    call_instance_id: String,
    offer_id: String,
}

impl EndedCall {
    pub(crate) fn of_reconnect(rc: &PendingReconnect) -> Self {
        EndedCall {
            caller: rc.caller,
            peer_username: rc.peer_username.clone(),
            peer_key: rc.peer_key.clone(),
            peer_device_key: rc.peer_device_key.clone(),
            peer_reply_to_mailbox: rc.peer_reply_to_mailbox.clone(),
            call_instance_id: rc.call_instance_id.clone(),
            offer_id: rc.offer_id.clone(),
        }
    }

    /// (A resume the peer has not joined: the offer it knows — see `terminal_offer_id`.)
    pub(crate) fn of_call(call: &CallCtl) -> Self {
        EndedCall {
            caller: call.caller,
            peer_username: call.peer_username.clone(),
            peer_key: call.peer_key.clone(),
            peer_device_key: call.peer_device_key.clone(),
            peer_reply_to_mailbox: call.peer_reply_to_mailbox.clone(),
            call_instance_id: call.call_instance_id.clone(),
            offer_id: call.terminal_offer_id().to_string(),
        }
    }
}

/// Tell the peer the call is over: the caller tells every verified device of the peer, the
/// callee the device that called. Returns the controls it queued (see
/// [`crate::outbox::queued_controls`]).
pub(crate) fn tell_peer(
    client: &Arc<Client>,
    s: &mut Session,
    ended: &EndedCall,
    reason: client_core::callstate::CallTerminalReason,
) -> std::collections::HashSet<(String, String)> {
    let before = crate::outbox::queued_controls(s);
    if ended.caller {
        send_call_terminal_everywhere(
            client,
            s,
            &ended.peer_username,
            &ended.peer_key,
            &ended.call_instance_id,
            &ended.offer_id,
            reason,
        );
    } else {
        let _ = send_call_terminal_to_device(
            client,
            s,
            &ended.peer_device_key,
            &ended.peer_reply_to_mailbox,
            &ended.call_instance_id,
            &ended.offer_id,
            reason,
        );
    }
    crate::outbox::queued_controls(s)
        .difference(&before)
        .cloned()
        .collect()
}

/// A call ended here while it was being resumed — the network may be down at either end,
/// which is often why it was — is told to the peer until the peer's window closes, not only
/// for the minute one terminal lives: a network back after that would find it expired, and
/// the peer showing "reconnecting…" for the rest of its window. Every [`RETELL_EVERY`]
/// (`every`), while what was last queued has still not got out, the end is sealed afresh.
/// Nothing is repeated once the relay has a copy, and nothing at all past `until`.
pub(crate) fn keep_telling(
    inner: Arc<Mutex<Session>>,
    client: Arc<Client>,
    ended: EndedCall,
    reason: client_core::callstate::CallTerminalReason,
    mut sent: std::collections::HashSet<(String, String)>,
    until: tokio::time::Instant,
    every: std::time::Duration,
) {
    eng().spawn(async move {
        loop {
            let next = tokio::time::Instant::now() + every;
            if next >= until {
                return;
            }
            tokio::time::sleep_until(next).await;
            let mut s = inner.lock().await;
            // Locked meanwhile: nothing can be sealed, and the queue went with the vault.
            if s.account.is_none() || sent.is_disjoint(&crate::outbox::queued_controls(&s)) {
                return;
            }
            crate::diag!("[call] the end of the call has not got out yet: telling the peer afresh");
            sent = tell_peer(&client, &mut s, &ended, reason);
            let _ = s.persist();
        }
    });
}

/// What a resume offer names, as the end that waits for it checks it.
pub(crate) struct ResumeOffer<'a> {
    pub(crate) sender_identity_key: &'a str,
    pub(crate) call_instance_id: &'a str,
    pub(crate) offer_id: &'a str,
    /// The room offered.
    pub(crate) call_id: &'a str,
    /// The room of the drop the offering end is resuming.
    pub(crate) resume_of: &'a str,
    pub(crate) created_at: u64,
    pub(crate) expires_at: u64,
}

/// The dropped call a resume offer resumes on this device, taken from where it waits —
/// `None`: the offer is not for anything here, and is dropped (it never rings).
///
/// A resume picks the camera, the screen and the microphone back up with no one pressing
/// anything, so it is taken only from the device that was in the call, exactly — not any
/// device of that account (only the in-call device ever sends one; the pair's owner is
/// decided between the two device keys) — for the same logical call, and only as the call
/// registry accepts it (live, not expired, not an offer already superseded).
///
/// Waiting in a resume room the peer never came to, a *newer* offer for the same drop —
/// the owner offers a fresh room for every one that did not bring the call back — moves
/// the call there (a stale copy of an older one, which the registry refuses, does not).
///
/// `resume_of` may name **any room this call has been in**, not only the one this end is
/// resuming from: a resumed session that broke with voice reaching one end only leaves one
/// end resuming the drop of that room and the other the drop before it, and each re-offers
/// naming its own. Matched on the one room, they waited for different drops until a window
/// closed. And never a room this device has already been in (see [`claim_room`]).
pub(crate) fn take_for_resume(s: &mut Session, o: &ResumeOffer) -> Option<PendingReconnect> {
    if s.used_rooms.contains(o.call_id) {
        return None;
    }
    let in_chain = |rooms: &[String]| rooms.iter().any(|room| room == o.resume_of);
    let waiting = s.reconnect.as_ref().is_some_and(|r| {
        in_chain(&r.rooms)
            && r.call_instance_id == o.call_instance_id
            && o.sender_identity_key == r.peer_device_key
            && super::auth::same_peer(&s.history, o.sender_identity_key, &r.peer_key)
    });
    let in_room = s.reconnect.is_none()
        && s.call.as_ref().is_some_and(|c| {
            c.unjoined_resume().is_some()
                && in_chain(&c.rooms)
                && c.call_instance_id == o.call_instance_id
                && c.offer_id != o.offer_id
                && o.sender_identity_key == c.peer_device_key
                && super::auth::same_peer(&s.history, o.sender_identity_key, &c.peer_key)
        });
    if !waiting && !in_room {
        return None;
    }
    let decision = s.calls().registry.receive_resume(
        o.call_instance_id,
        o.offer_id,
        o.created_at,
        o.expires_at,
        now_secs(),
    );
    match decision {
        client_core::callstate::ResumeDecision::Accepted => {}
        client_core::callstate::ResumeDecision::Duplicate if waiting => {}
        _ => return None,
    }
    if waiting {
        return s.reconnect.take();
    }
    let call = s.call.take().expect("checked above");
    let _ = call.stop.send(true);
    let of = call.unjoined_resume().cloned().expect("checked above");
    crate::diag!("[call] a newer resume offer: leaving the room the peer did not come to");
    Some(PendingReconnect::again(&call, &of))
}

/// Record that this device runs a media session in `call_id`; `false` if it already has,
/// and must not: a session derives the room's keys afresh and starts its frame counters
/// again, so a second one in the same room would seal under nonces the first already used.
/// Taken as the session starts, not at the join — a join that failed before that used no
/// key, and the same room may be tried again.
pub(crate) fn claim_room(s: &mut Session, call_id: &str) -> bool {
    s.used_rooms.insert(call_id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::system::tests::a_call;

    /// Mute pressed while the resume is joining its new room — after the drop, before the
    /// resumed session is installed — mutes the session that is coming up, from that
    /// moment. That gap used to belong to no state at all: the press failed with "no
    /// active call", and the session came up with a live microphone.
    #[tokio::test]
    async fn a_mute_pressed_while_the_resume_joins_mutes_the_resumed_session() {
        use std::sync::atomic::Ordering::Relaxed;
        let inner: Arc<Mutex<Session>> = Arc::default();
        let ring = client_core::callstate::random_call_id();
        inner.lock().await.call = Some(a_call(&ring, "old-room"));
        // The media leg drops, unmuted; the resume offer is agreed and the new room is
        // being joined (the session lock is released for that, as `spawn_call` does).
        let running = {
            let mut s = inner.lock().await;
            let call = s.call.take().expect("a call");
            s.reconnect = Some(PendingReconnect::of(&call));
            let rc = s.reconnect.take().expect("reconnecting");
            begin_resume(&mut s, rc, "new-room")
        };
        assert!(!running.muted.load(Relaxed));
        {
            let s = inner.lock().await;
            // Still the account's one call: nothing new can start or ring in the gap.
            assert!(!call_slot_free(&s));
            // `call_set_muted`, mid-join.
            live_media(&s)
                .expect("the call, joining its resume")
                .mute
                .set_user(true);
        }
        // The session already running reads it at once …
        assert!(
            running.muted.load(Relaxed),
            "the resumed session sends the microphone"
        );
        // … and installs the call muted.
        let installed = finish_resume(&mut *inner.lock().await, "new-room")
            .map(|r| r.rc.media.with_toggles(running))
            .unwrap();
        assert!(installed.mute.user() && installed.toggles.muted.load(Relaxed));
        assert!(inner.lock().await.resuming.is_none());
    }

    /// A call hung up while its resume joins: the session coming up finds it gone and is
    /// not installed, and the call's switches go with the hang-up (all off, silent).
    #[tokio::test]
    async fn a_resume_hung_up_while_it_joins_is_not_installed() {
        use std::sync::atomic::Ordering::Relaxed;
        let inner: Arc<Mutex<Session>> = Arc::default();
        let ring = client_core::callstate::random_call_id();
        let call = a_call(&ring, "old-room");
        call.media.toggles.camera_on.store(true, Relaxed);
        inner.lock().await.call = Some(call);
        let running = {
            let mut s = inner.lock().await;
            let call = s.call.take().expect("a call");
            let rc = PendingReconnect::of(&call);
            drop(call);
            begin_resume(&mut s, rc, "new-room")
        };
        // The hang-up path's own step: the resume is taken (and with it the call).
        let taken = inner.lock().await.resuming.take().expect("joining");
        drop(taken);
        assert!(!running.camera_on.load(Relaxed) && running.muted.load(Relaxed));
        assert!(finish_resume(&mut *inner.lock().await, "new-room").is_none());
        // And a failed join that finds it already ended does not end it twice.
        assert!(give_up_resume(&mut *inner.lock().await, "new-room", 0).is_none());
        assert!(call_slot_free(&*inner.lock().await));
    }

    /// A session with a live record for one logical call, as a dropped call leaves it.
    fn live_call(s: &mut Session, call_instance_id: &str, offer_id: &str) {
        let now = now_secs();
        let _ =
            s.calls()
                .registry
                .receive_offer(call_instance_id, offer_id, now, now + 40, now, 3600);
    }

    /// The call in its first room `O`, dropped, resumed into `R`, and `R`'s session ended:
    /// this end's state when it **did** hear the peer in `R` (a new drop, of `R`) or did
    /// **not** (back to waiting for the drop of `O`).
    fn after_r(s: &mut Session, heard_in_r: bool) -> (String, String) {
        let ci = client_core::callstate::random_call_id();
        let first_offer = client_core::callstate::random_call_id();
        live_call(s, &ci, &first_offer);
        let mut first = a_call("ring", "room-o");
        first.call_instance_id = ci.clone();
        first.offer_id = first_offer.clone();
        first.peer_key = first.peer_device_key.clone();
        let dropped = PendingReconnect::of(&first);
        // The resume into R, installed as `spawn_call` installs it.
        let r_offer = client_core::callstate::random_call_id();
        let now = now_secs();
        let _ = s
            .calls()
            .registry
            .receive_resume(&ci, &r_offer, now, now + 60, now);
        let mut in_r = a_call("ring", "room-r");
        in_r.call_instance_id = ci.clone();
        in_r.offer_id = r_offer;
        in_r.peer_key = in_r.peer_device_key.clone();
        in_r.resume_of = Some(dropped.resume_of());
        in_r.rooms = vec!["room-o".into(), "room-r".into()];
        in_r.voice
            .store(heard_in_r, std::sync::atomic::Ordering::Relaxed);
        s.reconnect = Some(if heard_in_r {
            PendingReconnect::of(&in_r)
        } else {
            PendingReconnect::again(&in_r, in_r.unjoined_resume().unwrap())
        });
        (ci, in_r.peer_device_key.clone())
    }

    fn offer<'a>(
        ci: &'a str,
        from: &'a str,
        offer_id: &'a str,
        room: &'a str,
        of: &'a str,
    ) -> ResumeOffer<'a> {
        let now = now_secs();
        ResumeOffer {
            sender_identity_key: from,
            call_instance_id: ci,
            offer_id,
            call_id: room,
            resume_of: of,
            created_at: now,
            expires_at: now + 60,
        }
    }

    /// A resumed session that broke with voice reaching one end only: that end resumes the
    /// drop of the new room `R`, the other the drop of `O`, so each re-offers naming a
    /// different room. Whichever way round, the end that waits takes the other's offer —
    /// they used to sit waiting for different drops until a window closed.
    #[tokio::test]
    async fn ends_that_heard_differently_in_a_resumed_room_still_meet() {
        // This end did not hear the peer in R: it waits for the drop of O; the owner, who
        // did, offers a fresh room for the drop of R.
        let mut s = Session::default();
        let (ci, peer) = after_r(&mut s, false);
        let id = client_core::callstate::random_call_id();
        assert!(
            take_for_resume(&mut s, &offer(&ci, &peer, &id, "room-s", "room-r")).is_some(),
            "waiting for the drop of O, the owner's offer for the drop of R was refused"
        );
        // This end heard the peer in R: a drop of R; the owner, who did not, offers a fresh
        // room for the drop of O.
        let mut s = Session::default();
        let (ci, peer) = after_r(&mut s, true);
        let id = client_core::callstate::random_call_id();
        assert!(
            take_for_resume(&mut s, &offer(&ci, &peer, &id, "room-s", "room-o")).is_some(),
            "waiting for the drop of R, the owner's offer for the drop of O was refused"
        );
        // Never an offer for some other call, or from a sibling of the peer's device.
        let mut s = Session::default();
        let (ci, peer) = after_r(&mut s, true);
        let id = client_core::callstate::random_call_id();
        assert!(take_for_resume(&mut s, &offer(&ci, &peer, &id, "room-s", "room-x")).is_none());
        assert!(
            take_for_resume(&mut s, &offer(&ci, "a-sibling", &id, "room-s", "room-r")).is_none()
        );
    }

    /// A room's key is used once on this device: a copy of an offer for a room it has
    /// already been in — re-posted every 10 s while the peer waits — is never taken again,
    /// and nothing joins a room twice.
    #[tokio::test]
    async fn a_room_this_device_has_been_in_is_never_joined_again() {
        let mut s = Session::default();
        let (ci, peer) = after_r(&mut s, false);
        s.used_rooms.insert("room-b".into());
        let id = client_core::callstate::random_call_id();
        // (The same offer, so the registry would call it a duplicate copy.)
        let _ =
            s.calls()
                .registry
                .receive_resume(&ci, &id, now_secs(), now_secs() + 60, now_secs());
        assert!(
            take_for_resume(&mut s, &offer(&ci, &peer, &id, "room-b", "room-o")).is_none(),
            "a copy of the offer for a room already joined was taken again"
        );
        assert!(s.reconnect.is_some(), "and the call still waits");
        assert!(claim_room(&mut s, "room-c"));
        assert!(!claim_room(&mut s, "room-c"), "a room was claimed twice");
    }

    /// A resumed call's room is joined by the pair's owner as the "caller", and that must
    /// not arm the outgoing ring timeout: a peer whose network is still down can take most
    /// of the window to come, and at 45 s the ring timer ended a call that had been up for
    /// minutes as "No answer" (rig, one-sided outage of 60 s).
    #[test]
    fn a_resume_room_is_not_an_outgoing_ring() {
        let resume = Setup::Resume(
            client_core::media::MediaToggles::default(),
            tokio::time::Instant::now(),
        );
        assert!(resume.ring_out(true).is_none());
        let start = Setup::Start {
            ring_expires_at: 1_000,
        };
        assert_eq!(start.ring_out(true), Some(1_000));
        assert!(start.ring_out(false).is_none());
    }

    /// The window is the peer's as much as ours: two minutes with a peer that holds a
    /// dropped call as long, forty seconds with one from before that does not.
    #[tokio::test]
    async fn the_window_follows_what_the_peer_holds() {
        let mut call = a_call("ring", "old-room");
        let now = tokio::time::Instant::now();
        call.peer_resumes = true;
        let long = PendingReconnect::of(&call).deadline - now;
        call.peer_resumes = false;
        let legacy = PendingReconnect::of(&call).deadline - now;
        use crate::state::{LEGACY_RESUME_WINDOW, RESUME_WINDOW};
        assert!(long >= RESUME_WINDOW && long < RESUME_WINDOW + std::time::Duration::from_secs(1));
        assert!(
            legacy >= LEGACY_RESUME_WINDOW
                && legacy < LEGACY_RESUME_WINDOW + std::time::Duration::from_secs(1)
        );
    }

    /// A resume whose room could not be joined, inside the window, is one attempt: the call
    /// goes back to waiting — still the account's call, still holding its switches — and the
    /// next offer is taken. Past the window, the same failure ends it.
    #[tokio::test]
    async fn a_failed_join_inside_the_window_goes_back_to_waiting() {
        let client = Arc::new(Client::new(
            "http://127.0.0.1:1",
            "ws://127.0.0.1:1",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        ));
        let mut s = Session::default();
        // (A session with an account is one that can still resume; this one stands in.)
        let call = a_call("ring", "old-room");
        let rc = PendingReconnect::of(&call);
        begin_resume(&mut s, rc, "new-room");
        // No account: a vault that locked meanwhile is the end of it.
        resume_did_not_join(&client, &mut s, "new-room");
        assert!(s.reconnect.is_none() && s.resuming.is_none());
        assert!(call_slot_free(&s));
    }

    /// The window closes on a resume that is in its room with nobody else in it: the call
    /// ends (connection lost), and nothing of it is left to hold the account.
    #[tokio::test]
    async fn a_window_that_closes_on_an_empty_room_ends_the_call() {
        let client = Arc::new(Client::new(
            "http://127.0.0.1:1",
            "ws://127.0.0.1:1",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        ));
        let mut s = Session::default();
        let mut resumed = a_call("ring", "new-room");
        resumed.resume_of = Some(crate::state::ResumeOf {
            old_call_id: "old-room".into(),
            old_offer_id: client_core::callstate::random_call_id(),
            deadline: tokio::time::Instant::now(),
        });
        let old_offer = resumed.resume_of.as_ref().unwrap().old_offer_id.clone();
        // Until the peer joins, a terminal names the offer the peer knows.
        assert_eq!(resumed.terminal_offer_id(), old_offer);
        s.call = Some(resumed);
        // Another drop's window closing touches nothing of this one.
        assert!(!expire_resume(&client, &mut s, "some-other-room"));
        assert!(s.call.is_some());
        assert!(expire_resume(&client, &mut s, "old-room"));
        assert!(s.call.is_none() && call_slot_free(&s));
        // A connected resume is the call, and no window of a past drop ends it.
        let mut joined = a_call("ring", "new-room");
        joined.resume_of = Some(crate::state::ResumeOf {
            old_call_id: "old-room".into(),
            old_offer_id: old_offer,
            deadline: tokio::time::Instant::now(),
        });
        joined
            .voice
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert_ne!(
            joined.terminal_offer_id(),
            joined.resume_of.as_ref().unwrap().old_offer_id
        );
        s.call = Some(joined);
        assert!(!expire_resume(&client, &mut s, "old-room"));
        assert!(s.call.is_some());
    }

    /// An ordinary hang-up: the room closes, and the terminal lands inside the grace — the
    /// page is never told "reconnecting", only that the call ended.
    #[tokio::test]
    async fn a_hang_up_inside_the_grace_never_shows_reconnecting() {
        let inner: Arc<Mutex<Session>> = Arc::default();
        inner.lock().await.reconnect = Some(PendingReconnect::of(&a_call("ring", "room")));
        let terminal = async {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            inner.lock().await.reconnect = None;
        };
        tokio::join!(
            announce_reconnecting(inner.clone(), "room".into()),
            terminal
        );
        let told = crate::engine::observed::take();
        assert!(!told.iter().any(|e| e.contains("reconnecting")), "{told:?}");
    }

    /// A real drop: still being resumed once the grace is over — "reconnecting…", once.
    #[tokio::test]
    async fn a_drop_still_resuming_after_the_grace_shows_reconnecting() {
        let inner: Arc<Mutex<Session>> = Arc::default();
        inner.lock().await.reconnect = Some(PendingReconnect::of(&a_call("ring", "room")));
        announce_reconnecting(inner.clone(), "room".into()).await;
        let told = crate::engine::observed::take();
        assert_eq!(
            told.iter().filter(|e| e.contains("reconnecting")).count(),
            1,
            "{told:?}"
        );
    }
}
