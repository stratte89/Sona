//! Emoji reactions on 1:1 and group messages.
//!
//! A reaction is applied to this device's copy and synced to everyone else's. The rule
//! that shapes this file: the two must not come apart. 1:1 reactions are queued in the
//! durable outbox before anything is posted, so they survive being offline; where a send
//! can still fail outright, the local change is undone rather than left showing.

use crate::*;

/// Toggle an emoji reaction on a 1:1 message: update our own copy and send the E2E
/// reaction so the peer's copy updates too. `add` sets it, `!add` removes it.
#[tauri::command]
pub async fn react(
    state: tauri::State<'_, AppState>,
    username: String,
    peer: String,
    msg_id: String,
    emoji: String,
    add: bool,
) -> Result<(), String> {
    let emoji = emoji.trim().to_string();
    if emoji.is_empty() || emoji.chars().count() > 8 {
        return Err("bad emoji".into());
    }
    let mut s = state.inner.lock().await;
    let client = s.client.clone().ok_or("not configured")?;
    // Did this toggle change anything? Needed to undo it exactly if the send below
    // cannot even be prepared — a reaction this device shows and nobody else will ever
    // receive is the failure this function exists to rule out.
    let changed = s
        .history
        .message(peer.trim(), msg_id.trim())
        .map(|m| own_reaction(m, &emoji) != add);
    if !s.history.react(peer.trim(), msg_id.trim(), "", &emoji, add) {
        return Err("no such message".into());
    }
    let undo = |s: &mut Session| {
        if changed == Some(true) {
            s.history
                .react(peer.trim(), msg_id.trim(), "", &emoji, !add);
        }
    };
    // Note-to-self: reactions are local bookmarks — nothing to send anywhere.
    if peer.trim() == client_core::NOTE_TO_SELF_PEER {
        return s.persist();
    }
    let contact = contact_for(username.trim(), peer.trim());
    if s.multi_device {
        let sess = &mut *s;
        let account = sess.account.as_mut().ok_or("locked")?;
        let fan = match client
            .prepare_reaction_fanout(
                account,
                &mut sess.history,
                &contact,
                msg_id.trim().to_string(),
                emoji.clone(),
                add,
            )
            .await
        {
            Ok(fan) => fan,
            Err(e) => {
                undo(sess);
                return Err(e.to_string());
            }
        };
        // Every copy rides the durable outbox — the peer's as well as our own devices'.
        // The peer's copies used to be posted straight to the relay, after the local
        // reaction was already applied: one dropped connection and this device showed a
        // reaction the other side never got, with a "failed" toast that undid nothing.
        // Queued and persisted first, the reaction now survives being offline, a relay
        // hiccup or the app being closed, and goes out on the next drain (immediately,
        // on reconnect, or on the next wake).
        let mut queued = fan.immediate;
        queued.extend(fan.deferred);
        sess.history.outbox_push(queued, now_secs());
        sess.persist()?;
        drop(s);
        spawn_outbox_drain(state.inner.clone(), client.clone(), 0);
    } else {
        let account = s.account.as_mut().ok_or("locked")?;
        if let Err(e) = client
            .send_reaction(account, &contact, msg_id.trim(), &emoji, add)
            .await
        {
            undo(&mut s);
            return Err(e.to_string());
        }
        s.persist()?;
    }
    Ok(())
}

/// Whether this device's own user already has `emoji` on the message (our own
/// reactions are stored under the empty reactor).
fn own_reaction(m: &client_core::StoredMessage, emoji: &str) -> bool {
    m.reactions
        .iter()
        .any(|r| r.reactor.is_empty() && r.emoji == emoji)
}

/// Toggle an emoji reaction on a group message (pairwise fan-out to each other member).
#[tauri::command]
pub async fn react_group(
    state: tauri::State<'_, AppState>,
    group_id: String,
    msg_id: String,
    emoji: String,
    add: bool,
) -> Result<(), String> {
    let emoji = emoji.trim().to_string();
    if emoji.is_empty() || emoji.chars().count() > 8 {
        return Err("bad emoji".into());
    }
    let mut s = state.inner.lock().await;
    let client = s.client.clone().ok_or("not configured")?;
    {
        let g = s.history.group(&group_id).ok_or("no such group")?;
        crate::cmd::groups::ensure_in_group(g)?;
    }
    let changed = s
        .history
        .group_message(&group_id, msg_id.trim())
        .map(|m| own_reaction(m, &emoji) != add);
    if !s
        .history
        .react_group(&group_id, msg_id.trim(), "", &emoji, add)
    {
        return Err("no such message".into());
    }
    let g = s.history.group(&group_id).ok_or("no such group")?;
    let group = group_from_record(&group_id, g);
    let account = s.account.as_mut().ok_or("locked")?;
    if let Err(e) = client
        .send_group_reaction(account, &group, msg_id.trim(), &emoji, add)
        .await
    {
        // Put the thread back the way it was. Leaving the reaction applied would show
        // it here while some or all members never received it, and the next unrelated
        // save would make that permanent. Whoever did receive it converges when the
        // user taps again: a reaction toggle is idempotent on the receiving side.
        if changed == Some(true) {
            s.history
                .react_group(&group_id, msg_id.trim(), "", &emoji, !add);
        }
        // The ratchets of the members that were reached have advanced.
        let _ = s.persist();
        return Err(e.to_string());
    }
    s.persist()
}
