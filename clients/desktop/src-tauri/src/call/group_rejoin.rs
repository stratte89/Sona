//! Getting (back) into a group call that runs without us — we left it, we were rung and did
//! not answer, or our app restarted while we were in it.
//!
//! The group's call button used to start a *new* call whatever ran: every member in the
//! running one was busy, nobody was rung, and it ended "No one answered" 45 s later. Now,
//! when this device believes a call of the group runs (`group_seen`), the button gets into
//! that call instead, and it does so with nothing but what a member coming back from a
//! dropped leg already sends (`group_recover`) — so a member on 0.1.69 takes us in:
//!
//! * The call is installed here first (no ring: our audio, its engine, the call's identity
//!   from what we saw of it), then every other member hears from us, inside its pair's
//!   ratchet, with a `resume`-flagged offer for that call — which never rings, and which a
//!   member in the call takes as our presence (a member not in it drops it).
//! * For a pair **we own** (our key the smaller) we offer a fresh room and sit in it, as a
//!   pair's owner does for a member whose leg dropped (`group_recover::run_owner`): reposted
//!   on that cadence while they have not come. For a pair **they own** we say we are here
//!   (`run_member`, at once and again [`REASK`] later — an owner that still holds an unused
//!   room for us, from the ring we did not answer, joins it on the first and offers it on
//!   the second), and they offer their room. A member's device we cannot name (several
//!   devices, none seen in the call) gets one offer; it decides the pair.
//! * Rooms a pair's owner offered us while we were out (`group_seen::HeldRoom`) are joined
//!   at once.
//! * **Nobody there** — no pair heard and no member's offer within [`PROBE`] (and no member
//!   said the call ran in the last [`FRESH_SECS`]) — is a call that ended unseen: we tell
//!   every member we are not coming, remember the call as over, and the caller starts a fresh
//!   call (it rings). Members there but no pair up within [`GIVE_UP`]: we stop trying and say
//!   so; the button still offers the call.
//!
//! Our ring tombstone for the call (we declined it, missed it, left it) stays as it is: it
//! still stops a late ring for it from ringing. So the registry does not decide a call we
//! came back to — neither its install (`group_join::install_group_call`) nor its legs
//! (`group_pump`).

use std::collections::HashMap;
use std::time::Duration;

use super::group_recover::{register, run_member_paced, run_owner, Pair, Recovery};
use super::group_seen::SeenCall;
use crate::*;

/// No pair heard and no member's word within this: nobody is in the call.
pub(crate) const PROBE: Duration = Duration::from_secs(8);
/// No pair heard within this, though members answered: we stop trying.
pub(crate) const GIVE_UP: Duration = Duration::from_secs(20);
/// Our second word to a pair's owner (see the module doc).
pub(crate) const REASK: Duration = Duration::from_millis(2500);
/// A member said the call ran this recently: it is not given up on at [`PROBE`].
const FRESH_SECS: u64 = 60;
/// What a join of a call known to be over says (the caller starts a fresh one).
pub(crate) const CALL_OVER: &str = "the group call is over";

/// A call this device came back to (`GroupCallCtl::rejoin`).
pub(crate) struct Rejoin {
    /// A member said something about the call since we came back (an offer for it).
    pub(crate) evidence: bool,
    /// What we believed when we began: put back if we leave before anyone was heard.
    pub(crate) was: Option<SeenCall>,
    /// What we believed of it at the moment it was installed — offers that came while the
    /// button's way in warmed up and opened the audio included — for [`begin`], which was
    /// handed what we believed when the button was pressed.
    pub(crate) latest: Option<SeenCall>,
    pub(crate) probe: Duration,
    pub(crate) give_up: Duration,
}

impl Default for Rejoin {
    fn default() -> Self {
        Rejoin {
            evidence: false,
            was: None,
            latest: None,
            probe: PROBE,
            give_up: GIVE_UP,
        }
    }
}

impl Rejoin {
    /// For the call `call_instance` of `group_id`, being installed now.
    pub(crate) fn installed(s: &Session, group_id: &str, call_instance: &str) -> Rejoin {
        Rejoin {
            latest: s
                .group_seen
                .get(group_id)
                .filter(|seen| seen.call_instance == call_instance)
                .cloned(),
            ..Default::default()
        }
    }
}

/// What we believed when the button was pressed (`pressed`), brought up to what we believed
/// when the call was installed (`latest`, the same belief with whatever came meanwhile: who
/// said they are in it or left it, and owners' rooms — the newest of each owner's kept).
fn merged(pressed: SeenCall, latest: Option<SeenCall>) -> SeenCall {
    let Some(mut latest) = latest.filter(|l| l.call_instance == pressed.call_instance) else {
        return pressed;
    };
    for (key, room) in pressed.rooms {
        let newer = latest
            .rooms
            .get(&key)
            .is_none_or(|held| room.offered_at > held.offered_at);
        if newer {
            latest.rooms.insert(key, room);
        }
    }
    latest.heard_at = latest.heard_at.max(pressed.heard_at);
    latest.elsewhere |= pressed.elsewhere;
    latest
}

/// The ring's deadlines when we never saw them (we came back on a member's `resume` offer
/// alone): already over, so nothing is answered as if the ring ran.
fn unknown_deadline() -> GroupRingDeadline {
    let now = now_secs();
    GroupRingDeadline {
        created_at: now,
        ring_expires_at: now,
        expires_at: now,
    }
}

/// `group_call_start` for a group whose call this device believes runs: get into it.
/// `Err(CALL_OVER)`: it is known to be over by now (the caller starts a fresh one).
pub(crate) async fn rejoin_group_call(
    inner: &Arc<Mutex<Session>>,
    seen: SeenCall,
) -> Result<(), String> {
    let (client, me, my_key, group_name, others) = {
        let s = inner.lock().await;
        let client = s.client.clone().ok_or("not configured")?;
        let account = s.account.as_ref().ok_or("locked")?;
        let me = account.account_id().to_string();
        let my_key = account.ratchet_ref().identity_key();
        let group = s.history.group(&seen.group_id).ok_or("unknown group")?;
        crate::cmd::groups::ensure_in_group(group)?;
        let others: Vec<String> = group
            .members
            .iter()
            .filter(|m| m.username != me)
            .map(|m| m.username.clone())
            .collect();
        (client, me, my_key, group.name.clone(), others)
    };
    crate::diag!(
        "[group] joining the running call {} of {}",
        seen.call_instance.chars().take(8).collect::<String>(),
        seen.group_id.chars().take(8).collect::<String>()
    );
    // Off-lock, bounded as a join's: every member's verified roster (their devices) and
    // ours — what sealing to them needs.
    let warmed = tokio::time::timeout(super::group_join::JOIN_WARM_UP_GIVEUP, async {
        for member in &others {
            warm_call_routes(inner, &client, member).await;
        }
        warm_call_routes(inner, &client, &me).await;
    })
    .await;
    if warmed.is_err() {
        return Err("the group call could not be prepared in time".into());
    }
    // Installed first, then announced: a hang-up pressed meanwhile (the page hangs up a
    // late `outgoing`) then finds the call. The page's `video_ready` may come first; it
    // reads it either way.
    let ring_handle = client_core::callstate::random_call_id();
    let installed = super::group::spawn_group_call(
        inner,
        &client,
        seen.group_id.clone(),
        group_name.clone(),
        seen.call_instance.clone(),
        seen.ring_id.clone(),
        ring_handle.clone(),
        seen.coordinator.clone(),
        seen.deadline.unwrap_or_else(unknown_deadline),
        my_key,
        HashMap::new(),
        super::group_join::GroupSetup::Rejoin,
    )
    .await?;
    eng().emit(
        "group_call",
        serde_json::json!({
            "kind": "outgoing",
            "group_id": seen.group_id,
            "name": group_name,
            "rejoin": true,
        }),
    );
    eng().start_system_call(&ring_handle, &group_name, false, false);
    let (call_instance, group_id) = (seen.call_instance.clone(), seen.group_id.clone());
    begin(inner, &client, &call_instance, seen).await;
    let inner = inner.clone();
    // Watching this install: a hang-up and another press install the call again, and that
    // one has its own watch.
    let install = installed.install;
    eng().spawn(async move {
        if probe(&inner, &client, &call_instance, install).await {
            fresh_call(&inner, &group_id).await;
        }
    });
    Ok(())
}

/// Nobody was in the call we went back to: start a fresh one (it rings), as the button
/// would have with nothing believed.
async fn fresh_call(inner: &Arc<Mutex<Session>>, group_id: &str) {
    let started = async {
        let slot = CallSlot::reserve(inner).await?;
        let started = super::group::start_fresh_group_call(inner, group_id).await;
        slot.release().await;
        started
    }
    .await;
    if let Err(error) = started {
        eng().emit(
            "group_call",
            serde_json::json!({ "kind": "ended", "error": error }),
        );
    }
}

/// How we reach one member.
enum Way {
    /// We own the pair with this device: a room of ours, sat in.
    Own(String),
    /// This device owns it: we say we are here.
    Ask(String),
    /// Their device in the call is unknown: one offer, the pair decided there.
    Once,
}

/// The devices `username` may be in the call on: the one(s) seen in it, else every device
/// of their verified roster (their account key when they never linked one).
fn ways(s: &Session, seen: &SeenCall, my_key: &str, member: &client_core::GroupMember) -> Way {
    let mut keys: Vec<String> = seen
        .present
        .iter()
        .filter(|(_, u)| **u == member.username)
        .map(|(k, _)| k.clone())
        .collect();
    if keys.is_empty() && !seen.left.contains(&member.username) {
        keys = match s.history.pinned_roster(&member.username) {
            Some(pin) => pin.devices.iter().map(|d| d.identity_key.clone()).collect(),
            None => vec![member.identity_key.clone()],
        };
    }
    match keys.as_slice() {
        [key] if my_key < key.as_str() => Way::Own(key.clone()),
        [key] if key.as_str() < my_key => Way::Ask(key.clone()),
        _ => Way::Once,
    }
}

/// Our call of `call_instance` is installed (a rejoin): every other member hears from us,
/// the rooms held for us are joined, and each pair is pursued from our side.
pub(crate) async fn begin(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    call_instance: &str,
    seen: SeenCall,
) {
    // Another of our devices may be in it: the call is this one's now (`group_takeover`).
    // When we know it answered there, it is given a moment to leave before our legs come up,
    // so a member's page sees it go before it sees us come (an older one would show us as
    // reconnecting otherwise).
    let told = {
        let mut s = inner.lock().await;
        super::group_takeover::tell_siblings(client, &mut s, call_instance, &seen.ring_id);
        // What another of ours said of this call while we were on our way in, weighed now
        // (two devices pressing at once): we may be the one that hands it over.
        if super::group_takeover::weigh_kept(&mut s, call_instance) {
            return;
        }
        s.group_call
            .as_ref()
            .is_some_and(|g| g.call_instance == call_instance && g.takeover.said_at != 0)
    };
    if told && seen.elsewhere {
        tokio::time::sleep(super::group_takeover::HANDOVER).await;
    }
    let mut joins = Vec::new();
    let mut pursue: Vec<(bool, Pair, Recovery)> = Vec::new();
    {
        let mut once = Vec::new();
        let mut s = inner.lock().await;
        let me = s
            .account
            .as_ref()
            .map(|a| a.account_id().to_string())
            .unwrap_or_default();
        // The install just made (the account's `CallSlot` keeps another from being made
        // meanwhile): what is pursued from here is pursued for it.
        let mine = s
            .group_call
            .as_ref()
            .filter(|g| g.call_instance == call_instance)
            .map(|g| (g.my_key.clone(), g.install));
        let Some((my_key, install)) = mine else {
            return;
        };
        // What came while the way in warmed up and opened the audio (a member's room, say).
        let latest = s
            .group_call
            .as_mut()
            .and_then(|g| g.rejoin.as_mut())
            .and_then(|r| r.latest.take());
        let seen = merged(seen, latest);
        let members: Vec<client_core::GroupMember> = s
            .history
            .group(&seen.group_id)
            .map(|g| g.members.clone())
            .unwrap_or_default();
        let plan: Vec<(String, Way)> = members
            .iter()
            .filter(|m| m.username != me)
            .map(|m| (m.username.clone(), ways(&s, &seen, &my_key, m)))
            .collect();
        let Some(gc) = s
            .group_call
            .as_mut()
            .filter(|g| g.is(call_instance, install))
        else {
            return;
        };
        if let Some(rejoin) = gc.rejoin.as_mut() {
            rejoin.was = Some(seen.without_rooms());
        }
        for (key, room) in &seen.rooms {
            if room.until < now_secs() || !plan.iter().any(|(u, _)| *u == room.username) {
                continue;
            }
            let ticket = (room.call_id.clone(), room.key_b64.clone());
            // Its offer's word on the owner's device: the room is joined without any other
            // reaching us (they hear us in it).
            if let Some(caps) = &room.caps {
                if super::group_offer::caps_fresh(gc, key, &room.call_id, room.offered_at) {
                    gc.peer_caps.learn(key, caps);
                }
            }
            if let Some(ticket) =
                super::group_legs::owners_room(gc, key, &room.username, ticket, room.offered_at)
            {
                joins.push((key.clone(), ticket));
            }
        }
        for (username, way) in plan {
            let (own, key) = match way {
                Way::Own(key) => (true, key),
                Way::Ask(key) => (false, key),
                Way::Once => {
                    let ticket = client_core::call::CallTicket::mint();
                    gc.my_tickets
                        .insert(username.clone(), (ticket.call_id, ticket.key_b64));
                    once.push(username);
                    continue;
                }
            };
            if let Some(recovery) = register(gc, &key) {
                let pair = Pair {
                    inner: inner.clone(),
                    client: client.clone(),
                    call_instance: call_instance.to_string(),
                    install,
                    peer_key: key,
                    username,
                };
                pursue.push((own, pair, recovery));
            }
        }
        let (group_id, ring_id, coordinator) = (
            gc.group_id.clone(),
            gc.ring_id.clone(),
            gc.coordinator.clone(),
        );
        let tickets = gc.my_tickets.clone();
        let mut sealed = Vec::new();
        for username in once {
            if let Some(ticket) = tickets.get(&username) {
                if let Some(mut offers) = super::group_recover::seal_group_offer(
                    client,
                    &mut s,
                    &group_id,
                    call_instance,
                    &ring_id,
                    &coordinator,
                    &username,
                    ticket,
                ) {
                    sealed.append(&mut offers);
                }
            }
        }
        if !sealed.is_empty() {
            let _ = s.persist();
            let client = client.clone();
            eng().spawn(async move {
                let _ = tokio::time::timeout(
                    Duration::from_secs(8),
                    client.post_envelopes_concurrent(&sealed),
                )
                .await;
            });
        }
    }
    for (peer_key, (call_id, key_b64)) in joins {
        eng().spawn(super::group_legs::join_leg(
            inner.clone(),
            client.clone(),
            call_instance.to_string(),
            peer_key,
            call_id,
            key_b64,
            false,
        ));
    }
    for (own, pair, recovery) in pursue {
        if own {
            eng().spawn(run_owner(pair, recovery, None));
        } else {
            eng().spawn(run_member_paced(
                pair,
                recovery,
                vec![Duration::ZERO, REASK],
            ));
        }
    }
}

/// Where a call we came back to stands.
enum Stands {
    /// Gone (hung up, ended), or not one we came back to.
    Gone,
    /// A pair is heard: we are in.
    In,
    /// Not yet. `word`: a member has said something since we came back, or did shortly
    /// before.
    Waiting { word: bool },
}

fn stands(s: &Session, call_instance: &str, install: u64) -> Stands {
    let Some(gc) = s
        .group_call
        .as_ref()
        .filter(|g| g.is(call_instance, install))
    else {
        return Stands::Gone;
    };
    let Some(rejoin) = gc.rejoin.as_ref() else {
        return Stands::Gone;
    };
    let heard = gc.clock.ever_heard() || !gc.connected.lock().unwrap().is_empty();
    if heard {
        return Stands::In;
    }
    let fresh = rejoin
        .was
        .as_ref()
        .is_some_and(|w| now_secs().saturating_sub(w.heard_at) < FRESH_SECS);
    Stands::Waiting {
        word: rejoin.evidence || fresh,
    }
}

/// Watch a call we came back to — its install `install` — until a pair is heard. `true`:
/// nobody was in it — it is over, our side is ended and told, and the caller starts a fresh
/// call. Another install of the same call (we hung up and came back again) is not this
/// watch's: it has its own.
pub(crate) async fn probe(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    call_instance: &str,
    install: u64,
) -> bool {
    let Some((first, last)) = inner
        .lock()
        .await
        .group_call
        .as_ref()
        .filter(|g| g.is(call_instance, install))
        .and_then(|g| g.rejoin.as_ref())
        .map(|r| (r.probe, r.give_up))
    else {
        return false;
    };
    tokio::time::sleep(first).await;
    {
        let mut s = inner.lock().await;
        match stands(&s, call_instance, install) {
            Stands::Gone | Stands::In => return false,
            Stands::Waiting { word: true } => {}
            Stands::Waiting { word: false } => {
                return give_up(&mut s, client, call_instance, install, true);
            }
        }
    }
    tokio::time::sleep(last.saturating_sub(first)).await;
    let mut s = inner.lock().await;
    match stands(&s, call_instance, install) {
        Stands::Gone | Stands::In => false,
        Stands::Waiting { word } => give_up(&mut s, client, call_instance, install, !word),
    }
}

/// End a call we came back to and never got into. `over`: nobody was there — the call is
/// remembered as over (the caller starts a fresh one); otherwise members were there and we
/// could not reach them: what we believed is put back, and the page told we could not get
/// in. Either way every member hears we are not coming. Returns `over` if it ended it.
fn give_up(
    s: &mut Session,
    client: &Arc<Client>,
    call_instance: &str,
    install: u64,
    over: bool,
) -> bool {
    let Some(gc) = s
        .group_call
        .take_if(|g| g.is(call_instance, install) && g.rejoin.is_some())
    else {
        return false;
    };
    super::group_end::log_group_end(
        &gc,
        if over {
            "nobody in the call answered our return: it is over"
        } else {
            "no pair came up for our return"
        },
    );
    let _ = gc.stop.send(true);
    eng().end_system_call(
        &gc.ring_handle,
        if over {
            telecom::cause::LOCAL
        } else {
            telecom::cause::ERROR
        },
    );
    // A member who took a room of ours, or is offering one, stops waiting for us. Never the
    // coordinator's terminal, even when we are its device: that would end the call for all.
    if is_current(s, client) {
        super::group_control::send_group_call_terminal_everywhere(
            client,
            s,
            &gc.group_id,
            &gc.call_instance,
            &gc.ring_id,
            &gc.coordinator,
            client_core::callstate::CallTerminalReason::DeclinedHere,
        );
    }
    let _ = record_call_terminal(
        s,
        &gc.call_instance,
        &gc.ring_id,
        client_core::callstate::CallTerminalReason::DeclinedHere,
    );
    if over {
        super::group_seen::over(s, &gc.call_instance);
        eng().emit("group_call", serde_json::json!({ "kind": "rejoin_over" }));
    } else {
        if let Some(was) = gc.rejoin.and_then(|r| r.was) {
            super::group_seen::restore(s, was);
        }
        eng().emit(
            "group_call",
            serde_json::json!({ "kind": "ended", "error": "Couldn't get into the call" }),
        );
    }
    let _ = s.persist();
    over
}
