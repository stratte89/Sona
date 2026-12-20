//! The blind message store: holds opaque ciphertext for offline recipients, keyed
//! only by [`IdentityHash`]. No crypto, no plaintext, no sender index.
//!
//! Invariants (all fail-closed):
//! * Reject any envelope that is not zero-knowledge clean (carries a raw identifier).
//! * Route only by recipient hash; never store or index by sender.
//! * Cap per-mailbox depth so one recipient cannot be used to exhaust storage.
//! * Drop expired messages on access (TTL ceiling).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use protocol_types::{Envelope, IdentityHash};

/// Max undelivered messages held per recipient mailbox — a **backstop on count**, not
/// the primary bound; [`MAX_MAILBOX_BYTES`] is. Over either limit the mailbox evicts its
/// oldest arrivals rather than refusing new mail (see [`MessageStore::enqueue`]).
///
/// It used to be 100 with a hard refusal on top, which turned every mailbox into a
/// per-user resource with a public address and 100 units of headroom (SP-03): `POST
/// /v1/messages` is unauthenticated by design (sealed sender) and the mailbox hash is
/// computable from the username, so ~100 junk envelopes — about two minutes from one IP
/// under the 60/min limiter — made every legitimate sender see a hard `400` and the
/// victim's contacts see "Not sent", for up to the 30-day TTL if the victim's phone
/// stayed off.
pub const MAX_MAILBOX_DEPTH: usize = 2_000;

/// Max total ciphertext held per recipient mailbox. This is the real bound: filling it
/// costs the attacker real bandwidth instead of 100 tiny requests, and going over it
/// degrades the *oldest* mail rather than blocking new mail.
///
/// Sized far above any legitimate backlog. Envelopes carry ciphertext only —
/// attachments live in blob storage — and the REST body limit is 64 KiB, so a real
/// offline backlog is hundreds of KiB at the very most.
pub const MAX_MAILBOX_BYTES: usize = 4 * 1024 * 1024;

/// Server-side maximum message time-to-live. Every stored envelope is clamped to at most
/// `now + MAX_MESSAGE_TTL_SECS`, and a message with no client-set expiry defaults to it.
/// This guarantees mailboxes drain even if a client sets `expires_at: None`, so undelivered
/// state can't accumulate forever (M-3). 30 days is generous for offline delivery.
pub const MAX_MESSAGE_TTL_SECS: u64 = 30 * 24 * 3600;

/// Hard cap on the number of distinct recipient mailboxes held in memory. Per-mailbox
/// depth is already capped; this bounds the *count* so a flood to millions of random
/// recipient hashes can't exhaust memory (M-3). Large enough not to bite real deployments.
pub const MAX_MAILBOXES: usize = 500_000;

/// How long a mailbox remembers the id of a message its owner took (acked), and how many
/// it remembers: a copy of that message posted again meanwhile is the duplicate it is (see
/// [`MessageStore::enqueue`]). A sender's attempt written into a connection that died is
/// still transmitted when the network comes back — the kernel retransmits a closed socket's
/// unacknowledged data for up to about a quarter of an hour — and its first copy may long
/// have been delivered and taken by then. Stored again, the copy reached the recipient as a
/// message that cannot be opened (its keys were spent by the first). Only the id is kept,
/// in memory, never the message.
pub const TAKEN_KEEP_SECS: u64 = 3600;
pub const TAKEN_KEEP_PER_MAILBOX: usize = 512;
/// Over all mailboxes; past it nothing more is remembered until the prune frees some.
pub const TAKEN_KEEP_TOTAL: usize = 200_000;
/// Ids are the sender's to choose (clients use 32 hex characters); a longer one is not
/// remembered, so the memory stays small whatever is posted.
pub const TAKEN_ID_MAX: usize = 64;

/// Clamp a message's absolute expiry to the server ceiling. `None` (client set no expiry)
/// becomes the default ceiling; anything later than the ceiling is pulled back to it.
pub fn clamp_expiry(now: u64, requested: Option<u64>) -> u64 {
    let ceiling = now.saturating_add(MAX_MESSAGE_TTL_SECS);
    match requested {
        Some(exp) => exp.min(ceiling),
        None => ceiling,
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RelayError {
    #[error("rejected: envelope carries a raw identifier (zero-knowledge violation)")]
    ZkViolation,
    /// One envelope on its own does not fit a mailbox's whole byte budget. Not reachable
    /// by a flood — eviction handles those — so this stays an honest client error.
    #[error("rejected: message is too large for a mailbox")]
    MailboxFull,
    #[error("rejected: relay is at capacity")]
    StoreFull,
}

/// What one envelope costs against a mailbox's byte budget: the ciphertext plus a fixed
/// allowance for the routing fields and per-entry overhead. Approximate on purpose — the
/// budget is a resource bound, not an accounting ledger, and re-serializing every
/// envelope to measure it exactly would cost more than it is worth.
pub(crate) fn envelope_bytes(env: &Envelope) -> usize {
    env.ciphertext.len() + env.msg_id.len() + 256
}

/// Whether a held message is on disk yet. The relay holds a message in memory from the
/// moment it is posted, and its insert commits later, on the queue's writer; nothing may
/// reach a recipient before that commit, and a message whose insert failed is not held at
/// all (its sender was told "not stored" and sends again). Shared between the held copy
/// and the after-commit actions of the writes that store it.
#[derive(Debug, Default)]
pub struct Durable {
    /// Writes of this message submitted and not yet done (the first insert, and one per
    /// idempotent retry, which writes the held copy again).
    writes: AtomicUsize,
    /// One of them was committed.
    stored: AtomicBool,
}

impl Durable {
    /// A message just queued in memory, whose insert its caller submits now.
    fn queued() -> Arc<Self> {
        Arc::new(Self {
            writes: AtomicUsize::new(1),
            stored: AtomicBool::new(false),
        })
    }

    /// One more write of the held copy is submitted (an idempotent retry). Call it under
    /// the state lock, where the write is submitted.
    pub fn rewrite(&self) {
        self.writes.fetch_add(1, Ordering::SeqCst);
    }

    /// One of its writes is done, committed or not. `true` only for the commit that made it
    /// durable first: the one whose after-commit action hands it to the sockets, so each
    /// socket is handed it once.
    pub fn settle(&self, stored: bool) -> bool {
        // Stored before the count drops: whoever sees no write in flight sees the result.
        let first = stored && !self.stored.swap(true, Ordering::SeqCst);
        self.writes.fetch_sub(1, Ordering::SeqCst);
        first
    }

    /// Committed: it may be handed to a recipient.
    pub fn is_stored(&self) -> bool {
        self.stored.load(Ordering::SeqCst)
    }

    /// Every write of it is done and none was committed.
    fn lost(&self) -> bool {
        self.writes.load(Ordering::SeqCst) == 0 && !self.stored.load(Ordering::SeqCst)
    }
}

/// A [`Durable`] is one message's, so two are equal only if they are the same one.
impl PartialEq for Durable {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}
impl Eq for Durable {}

/// The outcome of a successful [`MessageStore::enqueue`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Stored {
    /// `true` = newly stored; `false` = nothing new (an already-expired message, or an
    /// idempotent duplicate the relay already holds).
    pub stored: bool,
    /// Ids evicted from the mailbox to make room, oldest first. The caller must delete
    /// these from durable storage too, or a restart would reload what was evicted.
    pub evicted: Vec<String>,
    /// For a newly stored message: its durability, with its first write counted. The
    /// caller submits that insert and settles it once done ([`Durable::settle`]); until
    /// then the message is held but handed to nobody.
    pub durable: Option<Arc<Durable>>,
}

/// One held message.
struct Held {
    env: Envelope,
    durable: Arc<Durable>,
}

/// In-memory blind message store. Keyed only by recipient hash.
#[derive(Default)]
pub struct MessageStore {
    mailboxes: HashMap<String, Vec<Held>>,
    /// Per mailbox, the ids of messages its owner took lately, each with the time it is
    /// forgotten, oldest first (see [`TAKEN_KEEP_SECS`]).
    taken: HashMap<String, VecDeque<(String, u64)>>,
    /// Entries in `taken`, over every mailbox.
    taken_total: usize,
}

impl MessageStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Accept an envelope for later delivery. `now` is unix-seconds (injected so the
    /// logic is testable without a clock). Enforces every relay invariant, fail-closed.
    ///
    /// [`Stored::stored`] is `false` for an already-expired message or an **idempotent
    /// duplicate** the relay already holds. Delivery is at-least-once: a client whose ACK
    /// was lost retries the same `msg_id`, and a message the recipient already received
    /// must return success, not an error — otherwise the sender shows "Not sent" for a
    /// message that went through. The caller skips the live push, the wake, and the DB
    /// write in that case.
    ///
    /// **Over-capacity evicts instead of refusing (SP-03).** A full mailbox used to hard-
    /// refuse, which handed anyone who could spell a username a delivery-denial primitive:
    /// sealed sender means the relay cannot attribute the flood to anyone, so the only
    /// thing it can change is the resource shape. Now the mailbox is bounded by bytes
    /// (plus a count backstop) and sheds its **oldest arrivals** to make room. Oldest-first
    /// is the one eviction order that helps: a flood is old by the time the message it was
    /// meant to block arrives, and time-critical traffic (call offers, terminals) is always
    /// the newest thing in the mailbox. It is not free — a determined flood can still push
    /// a genuine queued message out — but "expensive and lossy" beats "cheap and total",
    /// and honest senders keep getting `202` and real delivery instead of a hard failure.
    pub fn enqueue(&mut self, mut env: Envelope, now: u64) -> Result<Stored, RelayError> {
        if !env.is_zk_clean() {
            return Err(RelayError::ZkViolation);
        }
        // Defensive TTL ceiling (also enforced at the HTTP boundary): no message may
        // outlive `now + MAX_MESSAGE_TTL_SECS`, and a missing expiry gets the default.
        env.expires_at = Some(clamp_expiry(now, env.expires_at));
        // An already-expired message is silently dropped — nothing to store, and it
        // is not the sender's error that the recipient was slow to come online.
        if matches!(env.expires_at, Some(exp) if exp <= now) {
            return Ok(Stored::default());
        }
        let cost = envelope_bytes(&env);
        // One message that cannot fit an empty mailbox is a client bug, not a flood.
        if cost > MAX_MAILBOX_BYTES {
            return Err(RelayError::MailboxFull);
        }

        // Bound the number of distinct mailboxes: a brand-new recipient hash is refused
        // once the relay is at capacity (existing mailboxes still accept up to their depth).
        let key = env.to.as_str().to_string();
        // Already delivered and taken: a late copy of it (see [`TAKEN_KEEP_SECS`]). The same
        // answer as for a message still held — success, nothing new.
        if self
            .taken
            .get(&key)
            .is_some_and(|ids| ids.iter().any(|(id, _)| *id == env.msg_id))
        {
            return Ok(Stored::default());
        }
        if !self.mailboxes.contains_key(&key) && self.mailboxes.len() >= MAX_MAILBOXES {
            return Err(RelayError::StoreFull);
        }
        let mailbox = self.mailboxes.entry(key).or_default();
        // Already holding this exact message: idempotent success (a retry after a lost
        // ACK), NOT a rejection. Re-storing would double-deliver; erroring would strand
        // a delivered message as "Not sent" on the sender. Checked before any eviction so
        // a retry can never cost the mailbox a message.
        if mailbox.iter().any(|m| m.env.msg_id == env.msg_id) {
            return Ok(Stored::default());
        }
        // Shed oldest-first until the newcomer fits. Expired entries go first and for
        // free — they were already dead, they just had not been swept yet.
        mailbox.retain(|m| !expired(&m.env, now));
        let mut held: usize = mailbox.iter().map(|m| envelope_bytes(&m.env)).sum();
        let mut evicted = Vec::new();
        while (held + cost > MAX_MAILBOX_BYTES || mailbox.len() >= MAX_MAILBOX_DEPTH)
            && !mailbox.is_empty()
        {
            let old = mailbox.remove(0);
            held -= envelope_bytes(&old.env);
            evicted.push(old.env.msg_id);
        }
        let durable = Durable::queued();
        mailbox.push(Held {
            env,
            durable: durable.clone(),
        });
        Ok(Stored {
            stored: true,
            evicted,
            durable: Some(durable),
        })
    }

    /// Drop every expired message and any mailbox left empty. Called by the relay's
    /// periodic reaper so delivered/expired state doesn't linger in memory (M-3).
    pub fn prune(&mut self, now: u64) {
        // Also a copy whose every write failed and that nobody dropped (its sender's
        // request ended before it heard the failure): not on disk, handed to nobody.
        self.mailboxes.retain(|_, mailbox| {
            mailbox.retain(|m| !expired(&m.env, now) && !m.durable.lost());
            !mailbox.is_empty()
        });
        self.taken.retain(|_, ids| {
            ids.retain(|(_, until)| *until > now);
            !ids.is_empty()
        });
        self.taken_total = self.taken.values().map(VecDeque::len).sum();
    }

    /// Fetch all currently-valid messages for a recipient, pruning anything expired.
    /// Does NOT delete delivered messages — the client sends explicit delivery receipts
    /// (acks) so a dropped connection never loses a message.
    pub fn fetch(&mut self, to: &IdentityHash, now: u64) -> Vec<Envelope> {
        self.backlog(to, now)
            .into_iter()
            .map(|(env, _)| env)
            .collect()
    }

    /// What a connecting socket is handed: every currently-valid message, in queue order,
    /// each with its durability — handed over only once its insert is committed.
    pub fn backlog(&mut self, to: &IdentityHash, now: u64) -> Vec<(Envelope, Arc<Durable>)> {
        let Some(mailbox) = self.mailboxes.get_mut(to.as_str()) else {
            return Vec::new();
        };
        mailbox.retain(|m| !expired(&m.env, now));
        mailbox
            .iter()
            .map(|m| (m.env.clone(), m.durable.clone()))
            .collect()
    }

    /// Remove a delivered message by id (called on a client delivery receipt), and remember
    /// its id for a while (see [`TAKEN_KEEP_SECS`]) — only if it was held: an ack names
    /// nothing else into the memory. `true` if it was held: only then is there a row on
    /// disk for the ack to delete (every row the queue holds on disk is held here too).
    pub fn ack(&mut self, to: &IdentityHash, msg_id: &str, now: u64) -> bool {
        let Some(mailbox) = self.mailboxes.get_mut(to.as_str()) else {
            return false;
        };
        let Some(at) = mailbox.iter().position(|m| m.env.msg_id == msg_id) else {
            return false;
        };
        let taken = mailbox.remove(at).env;
        if taken.msg_id.len() > TAKEN_ID_MAX {
            return true;
        }
        // A copy after the message's own expiry would be dropped as expired anyway.
        let until = taken
            .expires_at
            .unwrap_or(u64::MAX)
            .min(now.saturating_add(TAKEN_KEEP_SECS));
        let ids = self.taken.entry(to.as_str().to_string()).or_default();
        if ids.len() >= TAKEN_KEEP_PER_MAILBOX {
            ids.pop_front();
            self.taken_total -= 1;
        }
        if self.taken_total >= TAKEN_KEEP_TOTAL {
            if ids.is_empty() {
                self.taken.remove(to.as_str());
            }
            return true;
        }
        ids.push_back((taken.msg_id, until));
        self.taken_total += 1;
        true
    }

    /// The copy of `msg_id` this mailbox holds, if it holds one, with its durability (an
    /// idempotent retry re-persists the held copy, never the retry's).
    pub fn held(&self, to: &IdentityHash, msg_id: &str) -> Option<(&Envelope, &Arc<Durable>)> {
        self.mailboxes
            .get(to.as_str())?
            .iter()
            .find(|m| m.env.msg_id == msg_id)
            .map(|m| (&m.env, &m.durable))
    }

    /// A write of a held message failed: if it is still this copy (`durable`), no other
    /// write of it is in flight and none was committed, stop holding it — it was handed
    /// to nobody, its sender was told it was not stored, and the disk does not have it.
    /// A retry of it is then stored afresh. `true` if it was dropped.
    pub fn drop_lost(&mut self, to: &IdentityHash, msg_id: &str, durable: &Arc<Durable>) -> bool {
        let Some(mailbox) = self.mailboxes.get_mut(to.as_str()) else {
            return false;
        };
        let before = mailbox.len();
        mailbox.retain(|m| {
            !(m.env.msg_id == msg_id && Arc::ptr_eq(&m.durable, durable) && durable.lost())
        });
        mailbox.len() < before
    }

    pub fn depth(&self, to: &IdentityHash) -> usize {
        self.mailboxes.get(to.as_str()).map_or(0, |m| m.len())
    }

    /// Drop a whole mailbox (account deletion). Undelivered ciphertext for a deleted
    /// account has no recipient anymore — keeping it would only preserve traffic
    /// metadata at rest.
    pub fn purge(&mut self, to: &str) {
        self.mailboxes.remove(to);
        if let Some(ids) = self.taken.remove(to) {
            self.taken_total -= ids.len();
        }
    }
}

fn expired(env: &Envelope, now: u64) -> bool {
    matches!(env.expires_at, Some(exp) if exp <= now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol_types::{PayloadKind, WakeClass};

    fn env_for(to: &str, msg_id: &str, expires_at: Option<u64>) -> Envelope {
        Envelope {
            to: IdentityHash::from_identifier(to),
            ciphertext: "Y2lwaGVy".into(),
            kind: PayloadKind::Message,
            msg_id: msg_id.into(),
            expires_at,
            wake: Default::default(),
            raw_identifier: None,
        }
    }

    fn call_env(to: &str, msg_id: &str, expires_at: Option<u64>, wake: WakeClass) -> Envelope {
        Envelope {
            wake,
            ..env_for(to, msg_id, expires_at)
        }
    }

    #[test]
    fn enqueue_and_fetch_round_trip() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        store.enqueue(env_for("bob", "m1", None), 1000).unwrap();
        let msgs = store.fetch(&bob, 1000);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].msg_id, "m1");
    }

    #[test]
    fn zk_violation_is_rejected() {
        let mut store = MessageStore::new();
        let mut bad = env_for("bob", "m1", None);
        bad.raw_identifier = Some("bob-real-uuid".into());
        assert_eq!(store.enqueue(bad, 1000), Err(RelayError::ZkViolation));
    }

    #[test]
    fn duplicate_msg_id_is_idempotent() {
        let mut store = MessageStore::new();
        // First store is "newly stored"; a re-post of the same id is idempotent success
        // (Ok(false) = already held), NOT an error — an at-least-once retry of a message
        // the recipient already received must not surface to the sender as "Not sent".
        assert!(
            store
                .enqueue(env_for("bob", "m1", None), 1000)
                .unwrap()
                .stored
        );
        assert!(
            !store
                .enqueue(env_for("bob", "m1", None), 1000)
                .unwrap()
                .stored
        );
        // And it did not double-store.
        assert_eq!(
            store
                .fetch(&IdentityHash::from_identifier("bob"), 1000)
                .len(),
            1
        );
    }

    /// SP-03: a full mailbox must EVICT, never refuse. The count backstop and the byte
    /// budget both shed oldest-first, and the newcomer always lands — the whole point is
    /// that no amount of junk can make a mailbox reject a legitimate sender.
    #[test]
    fn an_over_full_mailbox_evicts_its_oldest_instead_of_refusing() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        for i in 0..MAX_MAILBOX_DEPTH {
            store
                .enqueue(env_for("bob", &format!("m{i}"), None), 1000)
                .unwrap();
        }
        let out = store
            .enqueue(env_for("bob", "legit", None), 1000)
            .expect("must not refuse");
        assert!(out.stored);
        assert_eq!(out.evicted, vec!["m0".to_string()], "oldest arrival goes");
        assert_eq!(store.depth(&bob), MAX_MAILBOX_DEPTH);
        let held = store.fetch(&bob, 1000);
        assert!(held.iter().any(|m| m.msg_id == "legit"));
        assert!(!held.iter().any(|m| m.msg_id == "m0"));
    }

    /// The byte budget is the real bound: a flood of large envelopes hits it long before
    /// the count backstop, and still cannot block delivery.
    #[test]
    fn the_byte_budget_evicts_before_the_count_backstop() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        let big = |id: &str| Envelope {
            ciphertext: "A".repeat(512 * 1024),
            ..env_for("bob", id, None)
        };
        let junk = 16;
        let shed: usize = (0..junk)
            .map(|i| {
                store
                    .enqueue(big(&format!("junk{i}")), 1000)
                    .unwrap()
                    .evicted
                    .len()
            })
            .sum();
        assert!(
            shed > 0,
            "the byte budget must bind long before the count cap"
        );
        assert!(store.depth(&bob) < junk);
        assert!(
            store.depth(&bob) < MAX_MAILBOX_DEPTH,
            "count cap was never reached — bytes did the work"
        );
        // And a normal-sized message still lands, which is the whole point.
        assert!(
            store
                .enqueue(env_for("bob", "legit", None), 1000)
                .unwrap()
                .stored
        );
        assert!(store.fetch(&bob, 1000).iter().any(|m| m.msg_id == "legit"));
    }

    /// Eviction must never cost a mailbox a message on an at-least-once retry: the
    /// duplicate check runs first, so a retry is idempotent success and evicts nothing.
    #[test]
    fn an_idempotent_retry_into_a_full_mailbox_evicts_nothing() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        for i in 0..MAX_MAILBOX_DEPTH {
            store
                .enqueue(env_for("bob", &format!("m{i}"), None), 1000)
                .unwrap();
        }
        let out = store.enqueue(env_for("bob", "m7", None), 1000).unwrap();
        assert!(!out.stored);
        assert!(out.evicted.is_empty());
        assert_eq!(store.depth(&bob), MAX_MAILBOX_DEPTH);
    }

    /// A single envelope larger than a whole mailbox budget is an honest client error,
    /// not a flood — this is the only path left that refuses.
    #[test]
    fn one_oversized_envelope_is_still_refused() {
        let mut store = MessageStore::new();
        let huge = Envelope {
            ciphertext: "A".repeat(MAX_MAILBOX_BYTES + 1),
            ..env_for("bob", "huge", None)
        };
        assert_eq!(store.enqueue(huge, 1000), Err(RelayError::MailboxFull));
    }

    #[test]
    fn expired_messages_are_pruned_on_fetch() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        store
            .enqueue(env_for("bob", "live", Some(2000)), 1000)
            .unwrap();
        store
            .enqueue(env_for("bob", "alsolive", None), 1000)
            .unwrap();
        let msgs = store.fetch(&bob, 2500);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].msg_id, "alsolive");
    }

    #[test]
    fn none_expiry_is_clamped_to_the_ttl_ceiling() {
        // A client that sets expires_at:None must not create an immortal message (M-3):
        // it lands with the default ceiling and prunes once past it.
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        store.enqueue(env_for("bob", "m1", None), 1000).unwrap();
        let stored = store.fetch(&bob, 1000);
        assert_eq!(stored[0].expires_at, Some(1000 + MAX_MESSAGE_TTL_SECS));
        // Past the ceiling it is gone.
        assert!(store
            .fetch(&bob, 1000 + MAX_MESSAGE_TTL_SECS + 1)
            .is_empty());
    }

    #[test]
    fn oversized_expiry_is_pulled_back_to_the_ceiling() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        // Requested far past the ceiling → clamped.
        store
            .enqueue(env_for("bob", "m1", Some(u64::MAX)), 1000)
            .unwrap();
        assert_eq!(
            store.fetch(&bob, 1000)[0].expires_at,
            Some(1000 + MAX_MESSAGE_TTL_SECS)
        );
    }

    /// Call signaling sets a call-scale expiry (~65 s). The relay must keep it exactly:
    /// clamping is a ceiling, never an extension, or a stale ring/terminal could be
    /// served to a device that reconnects minutes later.
    #[test]
    fn a_call_scale_expiry_is_kept_exactly_and_never_extended() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        let deadline = 1000 + 65;
        store
            .enqueue(
                call_env("bob", "offer", Some(deadline), WakeClass::Call),
                1000,
            )
            .unwrap();
        assert_eq!(store.fetch(&bob, 1000)[0].expires_at, Some(deadline));
        // One second past its own deadline the offer is gone, long before the generic
        // 30-day ceiling — a late reconnect can never be rung by it.
        assert!(store.fetch(&bob, deadline + 1).is_empty());
        assert_eq!(store.depth(&bob), 0);
    }

    /// A duplicate control (an at-least-once outbox retry) is idempotent success, and
    /// must not push the original's deadline out.
    #[test]
    fn a_duplicate_control_neither_double_stores_nor_extends_the_deadline() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        store
            .enqueue(
                call_env("bob", "terminal", Some(1065), WakeClass::CallControl),
                1000,
            )
            .unwrap();
        // Same msg_id, a much later expiry: accepted (the sender's ACK may have been
        // lost) but nothing changes.
        assert_eq!(
            store.enqueue(
                call_env("bob", "terminal", Some(9999), WakeClass::CallControl),
                1010,
            ),
            Ok(Stored::default())
        );
        assert_eq!(store.depth(&bob), 1);
        assert_eq!(store.fetch(&bob, 1010)[0].expires_at, Some(1065));
    }

    /// A control that arrives after its own deadline is accepted (the sender must not
    /// show a failure for a call that is over anyway) and stored nowhere.
    #[test]
    fn an_already_expired_control_is_accepted_but_never_stored() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        assert_eq!(
            store.enqueue(
                call_env("bob", "late", Some(999), WakeClass::CallControl),
                1000,
            ),
            Ok(Stored::default())
        );
        assert_eq!(store.depth(&bob), 0);
    }

    #[test]
    fn prune_drops_expired_and_empty_mailboxes() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        store
            .enqueue(env_for("bob", "gone", Some(2000)), 1000)
            .unwrap();
        store.prune(2500);
        assert_eq!(store.depth(&bob), 0);
        assert!(store.mailboxes.is_empty()); // empty mailbox reaped, not just emptied
    }

    #[test]
    fn ack_removes_delivered_message() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        store.enqueue(env_for("bob", "m1", None), 1000).unwrap();
        store.ack(&bob, "m1", 1000);
        assert_eq!(store.depth(&bob), 0);
    }

    /// A copy of a message posted again after the recipient took the first (a sender's
    /// attempt on a connection that died, transmitted when the network came back) is the
    /// duplicate it is: success, nothing stored — not a second delivery that cannot open.
    #[test]
    fn a_late_copy_of_a_taken_message_is_not_delivered_again() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        store
            .enqueue(env_for("bob", "m1", Some(5000)), 1000)
            .unwrap();
        store.ack(&bob, "m1", 1010);
        let again = store
            .enqueue(env_for("bob", "m1", Some(5000)), 1020)
            .unwrap();
        assert!(!again.stored);
        assert!(store.fetch(&bob, 1020).is_empty());
        // Another mailbox's copy of the same logical message is its own.
        assert!(
            store
                .enqueue(env_for("carol", "m1", Some(5000)), 1020)
                .unwrap()
                .stored
        );
        // Forgotten after the keep (or the message's own expiry, whichever is first); an
        // ack of something never held names nothing.
        store.ack(&bob, "never-held", 1030);
        store.prune(1010 + TAKEN_KEEP_SECS);
        assert!(store.taken.is_empty());
        assert!(
            store
                .enqueue(env_for("bob", "m1", Some(9000)), 4700)
                .unwrap()
                .stored
        );
    }

    /// An ack says whether it took a held message: only then is there a row to delete.
    #[test]
    fn an_ack_says_whether_it_took_a_held_message() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        store.enqueue(env_for("bob", "m1", None), 1000).unwrap();
        assert!(!store.ack(&bob, "never-held", 1000));
        assert!(!store.ack(&IdentityHash::from_identifier("carol"), "m1", 1000));
        assert!(store.ack(&bob, "m1", 1000));
        assert!(!store.ack(&bob, "m1", 1000), "taken already");
    }

    /// A held message whose write failed is dropped only once no write of it is in flight
    /// and none was committed — and only that copy, not a later one under the same id. The
    /// first write to commit is the one that hands it over; the backlog hands over only
    /// what is committed.
    #[test]
    fn a_message_whose_write_failed_is_held_no_longer() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        let first = store.enqueue(env_for("bob", "m1", None), 1000).unwrap();
        let durable = first.durable.unwrap();
        assert!(!store.backlog(&bob, 1000)[0].1.is_stored());
        // A retry writes the held copy again while the first write is in flight.
        durable.rewrite();
        assert!(!durable.settle(false), "the first write failed");
        assert!(
            !store.drop_lost(&bob, "m1", &durable),
            "a write of it is still in flight"
        );
        assert!(durable.settle(true), "the retry's commit hands it over");
        assert!(!store.drop_lost(&bob, "m1", &durable), "it is on disk");
        assert!(store.backlog(&bob, 1000)[0].1.is_stored());
        durable.rewrite();
        assert!(!durable.settle(true), "handed over once");

        // Nothing else in flight, nothing committed: dropped, and the next copy is new.
        let lost = store.enqueue(env_for("bob", "m2", None), 1000).unwrap();
        let lost = lost.durable.unwrap();
        assert!(!lost.settle(false));
        assert!(store.drop_lost(&bob, "m2", &lost));
        assert_eq!(store.depth(&bob), 1);
        let again = store.enqueue(env_for("bob", "m2", None), 1000).unwrap();
        assert!(again.stored);
        assert!(
            !store.drop_lost(&bob, "m2", &lost),
            "a stale failure does not drop a later copy"
        );
        assert_eq!(store.depth(&bob), 2);
        // One nobody dropped goes with the reaper's prune.
        let orphan = store.enqueue(env_for("bob", "m3", None), 1000).unwrap();
        orphan.durable.unwrap().settle(false);
        store.prune(1000);
        assert_eq!(store.depth(&bob), 2);
    }

    #[test]
    fn the_memory_of_taken_ids_is_bounded() {
        let mut store = MessageStore::new();
        let bob = IdentityHash::from_identifier("bob");
        for i in 0..(TAKEN_KEEP_PER_MAILBOX + 10) {
            let id = format!("m{i}");
            store.enqueue(env_for("bob", &id, None), 1000).unwrap();
            store.ack(&bob, &id, 1000);
        }
        assert_eq!(store.taken[bob.as_str()].len(), TAKEN_KEEP_PER_MAILBOX);
        assert_eq!(store.taken_total, TAKEN_KEEP_PER_MAILBOX);
        // The oldest are the ones forgotten.
        assert!(
            store
                .enqueue(env_for("bob", "m0", None), 1000)
                .unwrap()
                .stored
        );
        assert!(
            !store
                .enqueue(env_for("bob", "m20", None), 1000)
                .unwrap()
                .stored
        );
        // An id longer than any client's is not kept.
        let long = "x".repeat(TAKEN_ID_MAX + 1);
        store.enqueue(env_for("bob", &long, None), 1000).unwrap();
        store.ack(&bob, &long, 1000);
        assert_eq!(store.taken_total, TAKEN_KEEP_PER_MAILBOX);
        store.purge(bob.as_str());
        assert_eq!(store.taken_total, 0);
    }
}
