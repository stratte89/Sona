//! Where a message goes in its thread.
//!
//! A thread is kept in the order its messages reached this device, and that stored order
//! is the order shown: it is never re-sorted afterwards, so what the user has already read
//! does not move. Placement departs from plain arrival only where it has something better
//! than one clock compared with another:
//!
//! * **A message sent from this device** goes where the user sent it: it is recorded once
//!   its post returns, and what reached this device in between (on this device's own
//!   clock, at most [`SEND_RECORD_SECS`] after the send) goes below it.
//! * **One sending device's own clock.** A device's messages can arrive out of the order it
//!   sent them (two posts racing, a retry, our own jittered self-sync copies). A message
//!   is placed above that same device's messages that its clock says came later — within
//!   [`REORDER_SPAN_SECS`]; a gap larger than that is the device's clock having moved, not
//!   a reorder, and arrival wins.
//! * **Our own copies say where they go.** A copy of our message from another of our
//!   devices names the message it followed there (`after`); it goes right after that one
//!   here, however late it arrives. From a sender too old to name it (or if that message
//!   is not here), a copy that arrives promptly ([`OWN_COPY_PROMPT_SECS`]) goes back above
//!   what arrived here after it was sent, and a late one stays where it arrives.
//!
//! Two different accounts' clocks are never compared: a message from someone else is
//! never placed above anything another account already had in the thread because its
//! timestamp is older. Their clocks can be minutes, hours or a year apart.

use std::collections::{HashMap, HashSet};

use super::StoredMessage;
use crate::multidevice::SELF_SYNC_MAX_JITTER_SECS;

/// How far back by its own clock a device's message may be placed above that device's
/// later messages. Covers every real reorder — self-sync copies are jittered by at most
/// [`SELF_SYNC_MAX_JITTER_SECS`], racing posts by a round trip — while a device whose
/// clock steps back by more than this (an NTP correction, a fixed time zone) does not get
/// its next message filed above its last minute of conversation.
pub(crate) const REORDER_SPAN_SECS: u64 = 60;

/// A copy of our own message from another of our devices that names no place counts as
/// prompt — so it may go back above what arrived here since it was sent — when it arrives
/// at most this long after its send time: the self-sync jitter, the outbox's one-second
/// drain delay, and a few seconds for the network and for the two clocks to disagree.
pub(crate) const OWN_COPY_PROMPT_SECS: u64 = SELF_SYNC_MAX_JITTER_SECS + 7;

/// A message sent from this device goes above what reached this device at most this long
/// after it was sent — the time its post took. Anything later stays above it: an upload
/// that took minutes is not filed back to where it started.
pub(crate) const SEND_RECORD_SECS: u64 = 15;

/// How many trailing messages a placement looks at. A reorder only ever concerns the last
/// moments of a thread; this keeps an insert cheap on a years-long thread.
const PLACEMENT_SCAN: usize = 512;

/// What a message's sending device is stored as: enough of its identity key to tell a
/// thread's devices apart (96 bits of a base64 key), at a third of the size.
pub(crate) fn device_tag(key: &str) -> String {
    key.chars().take(16).collect()
}

/// Where a message being recorded came from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Source<'a> {
    /// Sent from this device.
    Here,
    /// From the device with this identity key.
    Device {
        key: &'a str,
        /// A copy of our own message, sent from another of our devices.
        own_copy: bool,
        /// For our own copy: the message it followed on the device that sent it.
        after: Option<&'a str>,
    },
    /// From a device that was not kept (content released from the group quarantine by
    /// an older build): it goes in at the end.
    Unknown,
}

/// How a message being recorded reached this device.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Arrival<'a> {
    /// This device's clock when it was recorded (for a message sent from this device, its
    /// send time).
    pub at: u64,
    pub source: Source<'a>,
}

impl<'a> Arrival<'a> {
    /// A message sent from this device, recorded at its send time.
    pub(crate) fn sent_here(sent_at: u64) -> Self {
        Self {
            at: sent_at,
            source: Source::Here,
        }
    }

    /// A message from `device`, recorded here at `at`.
    pub(crate) fn from_device(device: &'a str, at: u64) -> Self {
        Self {
            at,
            source: Source::Device {
                key: device,
                own_copy: false,
                after: None,
            },
        }
    }

    /// A copy of our own message from our other `device`, which had it right after `after`.
    pub(crate) fn own_copy(device: &'a str, at: u64, after: Option<&'a str>) -> Self {
        Self {
            at,
            source: Source::Device {
                key: device,
                own_copy: true,
                after,
            },
        }
    }

    /// Content released from the group quarantine at `at` (it was never shown, so it is
    /// placed as if it arrived now), from `device` if that was kept.
    pub(crate) fn released(device: Option<&'a str>, at: u64) -> Self {
        match device {
            Some(key) => Self::from_device(key, at),
            None => Self {
                at,
                source: Source::Unknown,
            },
        }
    }
}

/// Stamp `m` with how it arrived and insert it at its place (see the module docs).
pub(crate) fn insert_arrived(msgs: &mut Vec<StoredMessage>, mut m: StoredMessage, a: Arrival) {
    m.received_at = a.at;
    m.from_device = match a.source {
        Source::Device { key, .. } => Some(device_tag(key)),
        Source::Here | Source::Unknown => None,
    };
    let at = place(msgs, &m, a.source);
    msgs.insert(at, m);
}

/// The message a copy of ours names as the one it followed: the last one before `msg_id`
/// (or the last one, if `msg_id` is not in the thread yet) that every device has under the
/// same id — system chips are each device's own.
pub(crate) fn anchor_before(msgs: &[StoredMessage], msg_id: Option<&str>) -> Option<String> {
    let end = msg_id
        .and_then(|id| msgs.iter().rposition(|m| m.msg_id == id))
        .unwrap_or(msgs.len());
    msgs[..end]
        .iter()
        .rev()
        .find(|m| !m.system)
        .map(|m| m.msg_id.clone())
}

/// The index `m` goes in at.
fn place(msgs: &[StoredMessage], m: &StoredMessage, source: Source) -> usize {
    let len = msgs.len();
    let floor = len.saturating_sub(PLACEMENT_SCAN);
    let mut pos = len;
    let (tag, own_copy, after) = match source {
        Source::Unknown => return len,
        Source::Here => {
            // Above what arrived while it was being posted (both times on this clock).
            while pos > floor {
                let r = msgs[pos - 1].received_at;
                if r <= m.sent_at || r - m.sent_at > SEND_RECORD_SECS {
                    break;
                }
                pos -= 1;
            }
            return pos;
        }
        Source::Device {
            key,
            own_copy,
            after,
        } => (device_tag(key), own_copy, after),
    };
    let same_device = |p: &StoredMessage| p.from_device.as_deref() == Some(tag.as_str());
    // The sending device's own order: above the earliest of its messages that its clock
    // puts after this one, as far back as the first one it puts before (or at) it.
    for i in (floor..len).rev() {
        let p = &msgs[i];
        if !same_device(p) {
            continue;
        }
        if p.sent_at > m.sent_at && p.sent_at - m.sent_at <= REORDER_SPAN_SECS {
            pos = i;
            continue;
        }
        break;
    }
    if !own_copy {
        return pos;
    }
    // Our own copy that names its place: right after that message (and after whatever
    // that device sent before it), wherever that is.
    if let Some(i) = after.and_then(|id| msgs.iter().rposition(|p| p.msg_id == id)) {
        let mut at = i + 1;
        while at < len && same_device(&msgs[at]) && msgs[at].sent_at <= m.sent_at {
            at += 1;
        }
        return at.min(pos);
    }
    // One that does not, but arrived promptly: also above what reached this device after
    // it was sent.
    if m.received_at.saturating_sub(m.sent_at) <= OWN_COPY_PROMPT_SECS {
        while pos > floor {
            let p = &msgs[pos - 1];
            if same_device(p) || p.received_at <= m.sent_at {
                break;
            }
            pos -= 1;
        }
    }
    pos
}

/// Fold `src`'s messages that `dst` lacks into `dst` without moving anything `dst` already
/// has: each goes in right after the message that precedes it in `src` (at the top if
/// none does), so `src`'s own order is kept for what it contributes. An empty `dst` simply
/// takes `src`'s order.
pub(crate) fn merge_threads(dst: &mut Vec<StoredMessage>, src: &[StoredMessage]) {
    let in_dst: HashSet<&str> = dst.iter().map(|m| m.msg_id.as_str()).collect();
    let mut added: HashSet<&str> = HashSet::new();
    // What `src` adds, grouped by the message of `dst` it follows (`None` = the top).
    let mut head = Vec::new();
    let mut runs: HashMap<String, Vec<StoredMessage>> = HashMap::new();
    let mut anchor: Option<&str> = None;
    for m in src {
        if in_dst.contains(m.msg_id.as_str()) {
            anchor = Some(&m.msg_id);
            continue;
        }
        if !added.insert(&m.msg_id) {
            continue;
        }
        match anchor {
            Some(a) => runs.entry(a.to_string()).or_default().push(m.clone()),
            None => head.push(m.clone()),
        }
    }
    if head.is_empty() && runs.is_empty() {
        return;
    }
    let mut out = head;
    out.reserve(dst.len() + runs.values().map(Vec::len).sum::<usize>());
    for d in dst.drain(..) {
        let run = runs.remove(&d.msg_id);
        out.push(d);
        out.extend(run.into_iter().flatten());
    }
    *dst = out;
}
