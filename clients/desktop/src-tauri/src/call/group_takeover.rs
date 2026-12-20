//! One account in a group call on two of its devices: the newer one takes the call over.
//!
//! Pressing "Join call" on device B while device A of the same account is in the call used
//! to put the member in twice — every other member heard them twice. The rule (an owner's
//! decision): **the device that joins last has the call.** A refused join would lock the user
//! out whenever A only looks alive (crashed, battery gone, stuck reconnecting), and moving a
//! call from the desktop to the phone is what pressing Join on the second device means.
//!
//! * **B tells its own devices** it is in the call — the self-sync terminal every device
//!   that wins a ring's answer already sends its siblings (`AnsweredElsewhere`, under the
//!   call's ring id), sealed to each verified device of our account, plus its capsule for a
//!   sibling that is locked and ringing. B sends it when it gets into a call by the call
//!   button (`group_rejoin`) as well as by answering, and notes when (`Takeover::said_at`).
//! * **A, in that call, hands it over** ([`sibling_answered`]): only for that message from
//!   a device of our own verified roster (the caller checks `History::is_own_device`;
//!   nothing a relay or another member says can do it), naming the very call (instance and
//!   ring) A is in. A leaves quietly: no leave goes to the members — to them the account is
//!   still in the call — its legs simply close, a share it was showing is switched off on
//!   every viewer's screen first, and its page says the call moved. If A started the call,
//!   the answers of members still ringing keep coming to it and it keeps deciding them
//!   (`group_leave::keep_arbitrating`), as when a starter leaves a call others are in. The
//!   call button on A then offers "Join call" — which takes it back the same way.
//! * **Two devices at once** (each pressed Join within [`SAME_MOMENT`] of the other, by the
//!   relay's clock): the device with the smaller device id keeps the call — each decides
//!   the same from what the other said. A message older than this device's own way in is a
//!   late copy of something already settled, and is ignored.
//!
//! The other members need nothing new: a device's legs closing with no leave is a drop to
//! them, and from 0.1.71 a member does not treat it as one while another device of the same
//! account is heard in the call (`group_recover::account_heard`, `group_pump`).
//!
//! On 0.1.70, A cannot do this: it reads the message as a sibling answering a ring of its
//! call (which 0.1.70 already sends) — its ring's record closes, and it leaves the call at its
//! next leg event without a word; until then the member is heard twice, as before.

use client_core::callstate::{CallTerminalReason, CALL_SIGNAL_TTL_SECS};

use super::auth::local_group_coordinator;
use crate::*;

/// What a call holds for this (`GroupCallCtl::takeover`).
#[derive(Default)]
pub(crate) struct Takeover {
    /// When this install told our other devices it has the call (0: it did not).
    pub(crate) said_at: u64,
    /// Member devices heard in this install, and when each was last heard to come up
    /// (`group_recover::mark_heard`).
    pub(crate) heard: std::collections::HashMap<String, std::time::Instant>,
    /// Member devices the call moved away from: their legs ended (or were down) as another
    /// device of their member came up. Not taken back in on their own word while that one
    /// is heard (`group_recover::replaced`).
    pub(crate) moved: std::collections::HashSet<String>,
    /// Member devices that said they left while another of their member's was heard (that
    /// device's leave, not the member's): not brought back after their legs end.
    pub(crate) left: std::collections::HashSet<String>,
    /// Our own devices' words this install has answered by saying ours again, by device id:
    /// the stamp of the word answered (once per word).
    pub(crate) answered: std::collections::HashMap<String, u64>,
}

/// One of our own devices said it got into a call (its self-sync terminal, verified).
#[derive(Clone)]
pub(crate) struct Word {
    pub(crate) call_instance: String,
    pub(crate) ring_id: String,
    pub(crate) actor_device_id: String,
    /// When it said so (the relay's clock).
    pub(crate) said_at: u64,
}

/// Words kept for calls this device is not in yet (`SeenCalls::sibling_words`).
const WORDS_KEPT: usize = 8;

/// Two takeovers this close together (seconds, by the relay's clock on both devices) are the
/// same moment: the device id decides.
pub(crate) const SAME_MOMENT: u64 = 2;

/// How long the device taking the call over waits, after telling its siblings, before its
/// own legs come up — when it knows one of them answered the call. A member's page that
/// sees the old device's legs close after the new one's came up shows the member as
/// reconnecting (until 0.1.71, which knows better); the old device's legs close within a
/// round trip of the message, and a member announces a drop after half a second.
pub(crate) const HANDOVER: std::time::Duration = std::time::Duration::from_millis(800);

/// How long a share being shown when the call moves is given to be switched off on its
/// viewers' screens (the engine says `track_off` on its next tick of each leg) before the
/// legs close.
const SHARE_OFF: std::time::Duration = std::time::Duration::from_millis(400);

/// This device is in `call_instance` (ring `ring_id`) now, by the call button: our other
/// devices are told — one of them may be in it, and hands it over. Its stamp goes on the
/// call (`Takeover::said_at`). Under the session lock.
pub(crate) fn tell_siblings(
    client: &Arc<Client>,
    s: &mut Session,
    call_instance: &str,
    ring_id: &str,
) {
    if s.group_call
        .as_ref()
        .is_none_or(|g| g.call_instance != call_instance || !g.recover_cadence.redirect)
    {
        return;
    }
    let at = ring_terminal_selfsync(
        client,
        s,
        call_instance,
        ring_id,
        CallTerminalReason::AnsweredElsewhere,
    );
    took_over(s, call_instance, at);
}

/// Note on our call `call_instance` when we told our other devices we are in it (`at`, the
/// stamp the message carries; 0: we have no other device to tell).
pub(crate) fn took_over(s: &mut Session, call_instance: &str, at: u64) {
    if at == 0 {
        return;
    }
    if let Some(gc) = s
        .group_call
        .as_mut()
        .filter(|g| g.call_instance == call_instance)
    {
        gc.takeover.said_at = at;
    }
}

/// When this device got into `gc`, as its own devices compare it: the stamp of its own
/// message saying so; for the call's starter, the ring; else when it first heard anyone.
fn way_in(s: &Session, gc: &GroupCallCtl) -> Option<u64> {
    if gc.takeover.said_at != 0 {
        return Some(gc.takeover.said_at);
    }
    if local_group_coordinator(s, &gc.coordinator) {
        return Some(gc.deadline.created_at);
    }
    gc.clock.first_heard_wall()
}

/// A self-sync terminal from one of our own devices (`sender_key`, the caller has verified
/// it against our own roster; `actor_device_id`, the device it says it is): if it says that
/// device is now in the group call this one is in, this one hands the call over — or, a late
/// copy or a tie this device wins, keeps it and says so again. Whether it was about our
/// group call (nothing else is left to do with it). A word about a call this device is not
/// in is kept for a minute: if this device gets into that call meanwhile — it may be on its
/// way in right now, the two having pressed at once — the word is weighed then
/// ([`weigh_kept`]).
pub(crate) fn sibling_answered(
    s: &mut Session,
    sender_key: &str,
    call_instance: &str,
    ring_id: &str,
    reason: CallTerminalReason,
    actor_device_id: &str,
    expires_at: u64,
) -> bool {
    if reason != CallTerminalReason::AnsweredElsewhere
        || actor_device_id == s.history.self_device_id()
    {
        return false;
    }
    let me = s
        .account
        .as_ref()
        .map(|a| a.account_id().to_string())
        .unwrap_or_default();
    // The device it names must be the one that sealed it (the tie below is decided by device
    // id); otherwise it is nothing this device acts on — and it does not close our ring.
    let named_itself =
        super::auth::verified_sender_device(&s.history, &me, sender_key, actor_device_id);
    let word = Word {
        call_instance: call_instance.into(),
        ring_id: ring_id.into(),
        actor_device_id: actor_device_id.into(),
        said_at: expires_at.saturating_sub(CALL_SIGNAL_TTL_SECS),
    };
    if !in_it(s, &word) {
        if named_itself {
            keep_word(s, word);
        }
        return false;
    }
    if !named_itself {
        crate::diag!("[group] a word from our other device names another device: ignored");
        return true;
    }
    weigh(s, &word);
    true
}

/// This device is in the call `word` is about (instance and ring), and takes part in this.
fn in_it(s: &Session, word: &Word) -> bool {
    s.group_call.as_ref().is_some_and(|g| {
        g.call_instance == word.call_instance
            && g.ring_id == word.ring_id
            && g.recover_cadence.redirect
    })
}

/// Keep `word` for when this device is in its call (the newest per device, a minute).
fn keep_word(s: &mut Session, word: Word) {
    let now = now_secs();
    let words = &mut s.group_seen.sibling_words;
    words.retain(|w| {
        w.said_at.saturating_add(CALL_SIGNAL_TTL_SECS) >= now
            && !(w.call_instance == word.call_instance
                && w.actor_device_id == word.actor_device_id
                && w.said_at <= word.said_at)
    });
    if words.len() >= WORDS_KEPT {
        words.remove(0);
    }
    words.push(word);
}

/// This device is in `call_instance` now (and has said so): the words our other devices
/// said of it meanwhile are weighed as if they came now. Whether we handed the call over.
pub(crate) fn weigh_kept(s: &mut Session, call_instance: &str) -> bool {
    let now = now_secs();
    let mut words: Vec<Word> = Vec::new();
    s.group_seen.sibling_words.retain(|w| {
        if w.call_instance == call_instance {
            words.push(w.clone());
            false
        } else {
            w.said_at.saturating_add(CALL_SIGNAL_TTL_SECS) >= now
        }
    });
    for word in words {
        if word.said_at.saturating_add(CALL_SIGNAL_TTL_SECS) < now || !in_it(s, &word) {
            continue;
        }
        if weigh(s, &word) {
            return true;
        }
    }
    false
}

/// Our device `word.actor_device_id` says it got into the call this one is in: hand it
/// over, or — a late copy of something settled, or the same moment and our device id the
/// smaller — keep it and say so again (the other may have been on its way in when our own
/// word reached it; nothing else would make it leave). Whether we handed the call over.
fn weigh(s: &mut Session, word: &Word) -> bool {
    let Some(gc) = s.group_call.as_ref() else {
        return false;
    };
    let theirs = word.said_at;
    if let Some(ours) = way_in(s, gc) {
        let late = theirs.saturating_add(SAME_MOMENT) < ours;
        let same_moment = gc.takeover.said_at != 0 && theirs.abs_diff(ours) <= SAME_MOMENT;
        let we_win =
            same_moment && s.history.self_device_id().as_str() < word.actor_device_id.as_str();
        if late || we_win {
            crate::diag!(
                "[group] another of our devices said it took the call {}: we keep it",
                if late {
                    "before we did"
                } else {
                    "at the same moment"
                }
            );
            say_again(s, word, ours);
            return false;
        }
    }
    hand_over(s);
    true
}

/// We keep the call against `word`: our own word again, to our other devices, stamped when
/// we got in (or now, if that is older than a word may be) — once per word answered.
fn say_again(s: &mut Session, word: &Word, ours: u64) {
    let Some(client) = s.client.clone().filter(|c| is_current(s, c)) else {
        return;
    };
    let Some(gc) = s.group_call.as_mut() else {
        return;
    };
    if gc.takeover.answered.get(&word.actor_device_id) == Some(&word.said_at) {
        return;
    }
    gc.takeover
        .answered
        .insert(word.actor_device_id.clone(), word.said_at);
    let (call_instance, ring_id) = (gc.call_instance.clone(), gc.ring_id.clone());
    let now = now_secs();
    let stamp = if now.saturating_sub(ours) + 5 < CALL_SIGNAL_TTL_SECS {
        ours
    } else {
        now
    };
    let actor = s.history.self_device_id();
    let sess = &mut *s;
    let Some(account) = sess.account.as_mut() else {
        return;
    };
    if let Ok(envelopes) = client.call_terminal_selfsync_v2(
        account,
        &sess.history,
        &call_instance,
        &ring_id,
        CallTerminalReason::AnsweredElsewhere,
        &actor,
        stamp.saturating_add(CALL_SIGNAL_TTL_SECS),
    ) {
        let _ = post_call_controls(&client, s, &envelopes);
    }
}

/// Leave our group call to the other device of ours that is in it now: no word to the
/// members (the account is still in the call), the page told it moved, the call joinable
/// from here again. Under the session lock.
fn hand_over(s: &mut Session) {
    let Some(mut gc) = s.group_call.take() else {
        return;
    };
    super::group_end::log_group_end(&gc, "another of our devices took the call over");
    // The members still ringing answer to this device: it goes on deciding their answers.
    if local_group_coordinator(s, &gc.coordinator) {
        super::group_leave::keep_arbitrating(s, &mut gc);
    }
    let _ = record_call_terminal(
        s,
        &gc.call_instance,
        &gc.ring_id,
        CallTerminalReason::AnsweredElsewhere,
    );
    super::group_seen::moved(s, &gc);
    log_group_call_end(s, &gc.group_id, false, &gc.clock);
    let _ = s.persist();
    eng().emit("group_call", serde_json::json!({ "kind": "moved" }));
    // Not heard twice meanwhile.
    gc.media.mute.set_held(true);
    let toggles = &gc.media.toggles;
    let sharing = toggles
        .screen_on
        .swap(false, std::sync::atomic::Ordering::Relaxed);
    toggles
        .screen_audio_on
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let close = move || {
        let _ = gc.stop.send(true);
        gc.media.end_capture(); // before the platform hears the call is over
        eng().end_system_call(&gc.ring_handle, telecom::cause::ANSWERED_ELSEWHERE);
    };
    if sharing {
        // The viewers see the share end ("stopped"), not a member drop out mid-share.
        eng().spawn(async move {
            tokio::time::sleep(SHARE_OFF).await;
            close();
        });
    } else {
        close();
    }
}
