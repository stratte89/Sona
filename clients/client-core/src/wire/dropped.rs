//! What a dropped message frame was, as far as can be told from outside — split from
//! `decode.rs`, which reports it.

use crate::*;

/// What a message frame that was dropped looked like from outside — for a diagnostic line
/// and for deciding whether to warn the user. Carries no content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
    /// The envelope's declared kind (`None`: the envelope itself did not parse).
    pub kind: Option<PayloadKind>,
    /// The envelope's wake class.
    pub wake: Option<WakeClass>,
    /// `Some(true)`: a session-opening (pre-key) message; `Some(false)`: a ratchet
    /// message; `None`: the ciphertext did not parse.
    pub prekey: Option<bool>,
    pub why: DropReason,
    /// The sending device's identity key, when the message says it in the clear (a
    /// pre-key message) or it opened. For the caller to attribute — never to be logged.
    pub sender_key: Option<String>,
}

/// Why a message frame was dropped (see [`Dropped`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// The envelope or its ciphertext is not well-formed.
    Malformed,
    /// A ratchet message no session of ours opens: not for this device, a desynced
    /// session, or a repeat whose keys are already spent.
    NoSession,
    /// A pre-key message whose session we hold did not open with it (a replay or a
    /// corruption), or one that could not open a new session.
    NotOpened,
    /// It opened — the session is fine — but its payload is of a kind this version does
    /// not know (a newer peer's) or does not parse.
    UnknownPayload,
}

impl Dropped {
    /// Did this fail to *open* (as a desynced session would), as opposed to opening into
    /// something this version does not understand, or not being a message at all?
    pub fn failed_to_open(&self) -> bool {
        matches!(self.why, DropReason::NoSession | DropReason::NotOpened)
    }
}
