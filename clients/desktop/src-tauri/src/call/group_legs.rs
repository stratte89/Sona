//! A group call's pair legs dropping and coming back: what a leg that died leaves to do.
//!
//! A leg that dies *without* a group terminal is a network drop, not a leave: the pair's
//! owner (the smaller identity key) mints a fresh room and re-offers it after a short
//! grace, and the other side joins it (`establish_group_leg` — a room key is never reused).
//! The two sides notice the drop at different moments: the relay tells the one whose peer's
//! socket closed at once, while the other may hear of it only when the relay gives up on a
//! socket whose network vanished. So the owner's fresh room can reach the other side while
//! its own leg still looks alive — that ticket is held (`GroupCallCtl::held_reoffers`) and
//! taken here, when that side's leg does end.

use crate::*;

/// What a dropped leg leaves to do, decided under the session lock.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LegDropped {
    /// We own the pair: offer this member a fresh room (after the grace), until the pair is
    /// back (`group_recover`).
    pub(crate) reoffer_as: Option<String>,
    /// The owner's fresh room arrived before we noticed: join it now — (username, ticket),
    /// already taken for this pair (`join_leg` is all that is left).
    pub(crate) rejoin: Option<(String, (String, String))>,
}

/// The media pump's `PeerLeft` for `peer_key`, under the session lock. `name` is the
/// username its leg connected as, when it did.
pub(crate) fn leg_dropped(
    s: &mut Session,
    call_instance: &str,
    peer_key: &str,
    name: Option<String>,
) -> LegDropped {
    // Name resolution first (history), before the ctl borrow: the leg may have died before
    // it ever connected.
    let name = name.or_else(|| super::auth::member_username(&s.history, peer_key));
    let Some(gc) = s
        .group_call
        .as_mut()
        .filter(|g| g.call_instance == call_instance)
    else {
        return LegDropped::default();
    };
    gc.legs_added.remove(peer_key);
    let mut dropped = LegDropped::default();
    // Deliberate leavers (`departed`) are never re-rung, nor rejoined.
    let held = gc
        .held_reoffers
        .remove(peer_key)
        .filter(|held| held.until >= now_secs() && !gc.used_call_ids.contains(&held.call_id))
        .filter(|held| !gc.departed.contains(&held.username));
    if let Some(held) = held {
        // Taken here, under the lock, as `owners_room` takes a room: nothing between this
        // and the join can put another room in its place.
        gc.legs_added.insert(peer_key.to_string());
        gc.used_call_ids.insert(held.call_id.clone());
        gc.leg_rooms.insert(peer_key.to_string(), held.offered_at);
        dropped.rejoin = Some((held.username, (held.call_id, held.key_b64)));
        return dropped;
    }
    if let Some(name) = name {
        // Whether there is budget left is the recovery's to decide: it counts only what
        // reached the relay (`group_recover`).
        if gc.my_key.as_str() < peer_key && !gc.departed.contains(&name) {
            dropped.reoffer_as = Some(name);
        }
    }
    dropped
}

/// The pair's owner offered us its room `ticket`, stamped `offered_at` on its own clock (the
/// offer's `created_at`; 0 for a ticket held since the ring, before any re-offer). Decided
/// here, under the session lock and in the order offers are delivered — never in a spawned
/// task, where two offers handled back to back could be decided the other way round:
///
/// * a room already used once is refused (a key is used once, ever);
/// * while we are in a room for them on which they have never been heard, a newer one (by
///   the owner's stamp) is taken at once: the owner has moved on from the room we are
///   waiting in (the engine replaces the leg). Never an older one;
/// * while our leg to them is up, it is held for the moment that leg ends — unless the one
///   held is newer by the owner's stamp (equal stamps: this, the later delivery), or this
///   one is older than the room we are in;
/// * otherwise it is the room to join now: marked taken for this pair, and returned for
///   [`join_leg`]. A held room the owner stamped later than this one is taken instead.
pub(crate) fn owners_room(
    gc: &mut GroupCallCtl,
    peer_key: &str,
    username: &str,
    ticket: (String, String),
    offered_at: u64,
) -> Option<(String, String)> {
    let (call_id, key_b64) = ticket;
    if gc.used_call_ids.contains(&call_id) {
        return None;
    }
    let heard = gc.connected.lock().unwrap().contains_key(peer_key);
    let moved_on = !heard
        && gc
            .leg_rooms
            .get(peer_key)
            .is_some_and(|&ours| offered_at > ours);
    if gc.legs_added.contains(peer_key) && !moved_on {
        // (Never one older than the room we are in: it is not where the owner waits.)
        let newest = gc
            .held_reoffers
            .get(peer_key)
            .is_none_or(|held| offered_at >= held.offered_at)
            && gc
                .leg_rooms
                .get(peer_key)
                .is_none_or(|&ours| offered_at > ours);
        if newest {
            gc.held_reoffers.insert(
                peer_key.to_string(),
                crate::state::HeldReoffer {
                    username: username.to_string(),
                    call_id,
                    key_b64,
                    offered_at,
                    until: now_secs().saturating_add(client_core::callstate::CALL_SIGNAL_TTL_SECS),
                },
            );
        }
        return None;
    }
    let held = gc.held_reoffers.remove(peer_key).filter(|held| {
        held.offered_at > offered_at
            && held.until >= now_secs()
            && !gc.used_call_ids.contains(&held.call_id)
    });
    let offered_at = held.as_ref().map_or(offered_at, |held| held.offered_at);
    let (call_id, key_b64) = match held {
        Some(held) => (held.call_id, held.key_b64),
        None => (call_id, key_b64),
    };
    gc.legs_added.insert(peer_key.to_string());
    gc.used_call_ids.insert(call_id.clone());
    gc.leg_rooms.insert(peer_key.to_string(), offered_at);
    Some((call_id, key_b64))
}

/// Join a pair room already taken for `peer_key` (`owners_room`, `leg_dropped`, or the
/// owner path of `establish_group_leg`) and hand the leg to the engine — the network part,
/// with the session lock released. `caller`: we minted the room (we own the pair).
/// Whether our leg is in the room now (handed to the engine).
pub(crate) async fn join_leg(
    inner: Arc<Mutex<Session>>,
    client: Arc<Client>,
    call_instance: String,
    peer_key: String,
    call_id: String,
    key_b64: String,
    caller: bool,
) -> bool {
    // The install the room was taken for (it is spawned at once from there): the leg goes
    // to its engine, and a join that fails is its to deal with — not a later install's.
    let Some((leg_tx, install)) = inner
        .lock()
        .await
        .group_call
        .as_ref()
        .filter(|g| g.call_instance == call_instance)
        .map(|g| (g.leg_tx.clone(), g.install))
    else {
        return false;
    };
    match tokio::time::timeout(JOIN_TIMEOUT, client.join_call(&call_id))
        .await
        .unwrap_or_else(|_| Err(client_core::ClientError::Ws("join: timed out".into())))
    {
        Ok(media) => leg_tx
            .send(client_core::groupcall::GroupLeg {
                peer_key,
                media,
                key_b64,
                caller,
            })
            .is_ok(),
        Err(_) => {
            // Network blip: un-mark the pair so a later offer retries the leg. The room id
            // is released too — its key was never derived, so a retry is its first (and
            // only) use.
            let again = {
                let mut s = inner.lock().await;
                let name = super::auth::member_username(&s.history, &peer_key);
                let Some(gc) = s
                    .group_call
                    .as_mut()
                    .filter(|g| g.is(&call_instance, install))
                else {
                    return false;
                };
                gc.legs_added.remove(&peer_key);
                gc.used_call_ids.remove(&call_id);
                // And nothing else would try again: the pair's recovery does (unless one
                // is running — this join may be its own).
                name.filter(|name| !gc.departed.contains(name))
                    .and_then(|name| {
                        super::group_recover::register(gc, &peer_key).map(|r| (r, name))
                    })
            };
            if let Some((recovery, username)) = again {
                let pair = super::group_recover::Pair {
                    inner,
                    client,
                    call_instance,
                    install,
                    peer_key,
                    username,
                };
                super::group_recover::after_failed_join(pair, recovery, caller);
            }
            false
        }
    }
}

/// One room join may take this long: the WebSocket connect has no bound of its own, and
/// over a dead network it does not fail, it hangs.
const JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
