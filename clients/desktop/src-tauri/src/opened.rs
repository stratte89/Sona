//! Message ids this device opened lately.
//!
//! A sealed message opens once: its keys are spent by the opening. A second copy of one is a
//! repeat — a sender's retry that reached the relay after the first copy had been delivered
//! and taken (the relay keeps one copy only while it holds it): a post written into a
//! connection that died with the network still goes out when the network comes back, beside
//! the attempt that got through. That copy fails to open like a message from a desynced
//! session, and must not be reported as one ("a message arrived that could not be
//! decrypted… reset secure session") — the session is fine, and resetting it would break it.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;

/// How many ids are remembered (oldest forgotten first). Repeats arrive within seconds to
/// minutes of the first copy.
const KEPT: usize = 2048;

struct Opened {
    order: VecDeque<String>,
    ids: HashSet<String>,
}

fn opened() -> &'static Mutex<Opened> {
    static OPENED: std::sync::OnceLock<Mutex<Opened>> = std::sync::OnceLock::new();
    OPENED.get_or_init(|| {
        Mutex::new(Opened {
            order: VecDeque::new(),
            ids: HashSet::new(),
        })
    })
}

/// A message with this id was opened.
pub(crate) fn note(id: &str) {
    let mut o = opened()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !o.ids.insert(id.to_string()) {
        return;
    }
    o.order.push_back(id.to_string());
    if o.order.len() > KEPT {
        if let Some(old) = o.order.pop_front() {
            o.ids.remove(&old);
        }
    }
}

/// Was a message with this id opened here lately?
pub(crate) fn seen(id: &str) -> bool {
    opened()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .ids
        .contains(id)
}

/// A message frame was dropped unopened or unread (`Decoded::Ignore`). Notes what it was,
/// and says whether the user should be warned that a session may be desynced.
///
/// Never silently: a desynced ratchet makes every message from that peer vanish while both
/// ends still report "connected", and only the sender can heal it (`Client::
/// reset_sessions_with`). But only a message that failed to *open* can mean that. A repeat
/// of one opened here is not one (see the module doc); nor is one that opened into a kind
/// this version does not read (a newer peer's), nor a frame that is not a message at all.
/// The line carries no content, no key and no full id: the envelope's kind and wake class,
/// whether it opens a session, why it was dropped, whose device it names (a pre-key
/// message names its sender in the clear; a ratchet message names nobody), and an id tag
/// to match the sender's own lines.
pub(crate) fn warn_of_dropped(
    history: &client_core::History,
    id: Option<&str>,
    dropped: Option<&client_core::Dropped>,
) -> bool {
    let Some(id) = id else { return false };
    if seen(id) {
        crate::diag!("[delivery] a repeat of a message already opened: dropped");
        return false;
    }
    let Some(d) = dropped else { return false };
    let kind = d.kind.map_or("?".to_string(), |k| format!("{k:?}"));
    let wake = d.wake.map_or("?".to_string(), |w| format!("{w:?}"));
    let opens = match d.prekey {
        Some(true) => "session-opening",
        Some(false) => "ratchet",
        None => "unparsed",
    };
    let from = match d.sender_key.as_deref() {
        None => "names no sender",
        Some(k) if history.self_primary_key() == Some(k) || history.is_own_device(k) => {
            "from one of this account's devices"
        }
        Some(k) if history.device_owner(k).is_some() => "from a device of a known account",
        Some(_) => "from a device in no roster held here",
    };
    // The id is the sender's to choose: cut on a character boundary, never mid-character
    // (a panic here would kill the delivery loop before the ack, on every reconnect).
    let tag = id.char_indices().nth(8).map_or(id, |(at, _)| &id[..at]);
    let what = format!("{kind} {opens} message, wake {wake}, {from}, id {tag}…");
    if d.failed_to_open() {
        crate::diag!(
            "client: inbound message could not be decrypted ({:?}: {what}) — dropping it. \
             A contact's secure session is likely desynced; reset it from that chat's settings.",
            d.why
        );
        true
    } else {
        crate::diag!("[delivery] a message dropped unread ({:?}: {what})", d.why);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeat_is_known_and_the_oldest_are_forgotten() {
        let first = format!("opened-test-{}", std::process::id());
        assert!(!seen(&first));
        note(&first);
        assert!(seen(&first));
        for k in 0..KEPT {
            note(&format!("opened-test-filler-{k}"));
        }
        assert!(!seen(&first), "kept past its bound");
    }

    /// The id is the sender's: one cut mid-character must not panic (it would kill the
    /// delivery loop before the frame is acked, on every reconnect).
    #[test]
    fn a_dropped_message_with_any_id_is_noted() {
        let history = client_core::History::new();
        let dropped = client_core::Dropped {
            kind: None,
            wake: None,
            prekey: Some(false),
            why: client_core::DropReason::NoSession,
            sender_key: None,
        };
        for id in ["€€€€€€", "ab", "0123456789abcdef", ""] {
            assert!(warn_of_dropped(&history, Some(id), Some(&dropped)));
        }
        let unread = client_core::Dropped {
            why: client_core::DropReason::UnknownPayload,
            ..dropped
        };
        assert!(!warn_of_dropped(&history, Some("x€y"), Some(&unread)));
    }
}
