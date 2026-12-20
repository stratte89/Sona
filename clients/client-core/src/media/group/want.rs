//! Who wants which layer of a share, both ends of a pair leg.
//!
//! **Viewer** ([`Focus`], one per sharer whose share is on): the page says how it shows the
//! share *now* — on stage (`Full`), a thumbnail (`Thumb`), not at all (`None`) — and says
//! it as often and as jumpily as the page's layout changes (`groupshare::api::ShareFocus`,
//! no smoothing upstream). What goes to the sharer keeps the privacy promise
//! (`docs/THREAT_MODEL.md`, "Group calls & group screen share"): the full stream is asked
//! for only once the share has been on stage [`STAGE_AFTER`] without a break, and let go
//! only [`RELEASE_AFTER`] after it left — so what the relay can read off a pair room's
//! bandwidth changes within about a second of someone starting to watch, and about twenty
//! seconds after they stop, never with every click. A `want` goes out when what is asked
//! changes, at most one every [`WANT_EVERY`] (a change meanwhile goes when that has
//! passed), and again at once on every new leg to the sharer — the sharer's record of it
//! went with the old one's sequence.
//!
//! **Sharer** ([`Asked`], [`Served`], per viewer per track): a viewer's `want` is applied
//! only if its control sequence is above the last one applied (the control track accepts
//! cells out of order: an older `want` arriving late is history); a viewer that has said
//! nothing gets the thumbnail. What it is actually sent — the Fan may hold it on the
//! thumbnail although it asked for the full stream: `reduced` — is told it with `serving`,
//! on every change and on every new leg.
//!
//! **Viewer again** ([`Told`]): `serving` applied in control-sequence order; each change is
//! one `GroupMediaEvent::Serving` for the shell.
//!
//! Plain state machines on an injected clock: no task, no socket.

use std::time::{Duration, Instant};

use crate::groupshare::api::Layer;

/// The full stream is asked for once a share has been on stage this long without a break.
pub const STAGE_AFTER: Duration = Duration::from_millis(500);
/// ... and let go this long after it left the stage (if it has not come back meanwhile).
pub const RELEASE_AFTER: Duration = Duration::from_secs(20);
/// At most one `want` per share this often (a new leg excepted, which hears at once).
pub const WANT_EVERY: Duration = Duration::from_millis(500);

/// Control sequences of one kind of message on one leg: is this one newer than the last
/// one applied?
#[derive(Debug, Default, Clone, Copy)]
pub struct Newest(Option<u64>);

impl Newest {
    /// `seq` is newer than any applied before: it is applied now. An older or repeated one
    /// is history and is not.
    pub fn take(&mut self, seq: u64) -> bool {
        if self.0.is_some_and(|last| seq <= last) {
            return false;
        }
        self.0 = Some(seq);
        true
    }

    /// A new leg: its sequences start again.
    pub fn restart(&mut self) {
        self.0 = None;
    }
}

/// The viewer's side, for one sharer's share: the page's focus in, `want`s out.
#[derive(Debug, Default, Clone)]
pub struct Focus {
    /// What is asked for, once decided.
    asked: Option<Layer>,
    /// What the sharer was last sent on the current leg, and when.
    sent: Option<Layer>,
    sent_at: Option<Instant>,
    /// Since when the page has shown the share on stage without a break, or not.
    staged_since: Option<Instant>,
    unstaged_since: Option<Instant>,
}

impl Focus {
    pub fn new() -> Focus {
        Focus::default()
    }

    /// How the page shows the share now (`ShareFocus::get`). Call it on the engine's tick;
    /// returns the `want` to send now, if one is due.
    pub fn poll(&mut self, page: Layer, now: Instant) -> Option<Layer> {
        if page == Layer::Full {
            self.staged_since.get_or_insert(now);
            self.unstaged_since = None;
        } else {
            self.staged_since = None;
            self.unstaged_since.get_or_insert(now);
        }
        let held = |since: Option<Instant>, d: Duration| {
            since.is_some_and(|at| now.saturating_duration_since(at) >= d)
        };
        let full = self.asked == Some(Layer::Full);
        let asked = match page {
            Layer::Full if full || held(self.staged_since, STAGE_AFTER) => Layer::Full,
            // On stage but not for long enough yet: the thumbnail meanwhile (it shows
            // upscaled at once while the full stream comes).
            Layer::Full => Layer::Thumb,
            _ if full && !held(self.unstaged_since, RELEASE_AFTER) => Layer::Full,
            other => other,
        };
        self.asked = Some(asked);
        let spaced = self
            .sent_at
            .is_none_or(|at| now.saturating_duration_since(at) >= WANT_EVERY);
        if self.sent != Some(asked) && spaced {
            self.sent = Some(asked);
            self.sent_at = Some(now);
            return Some(asked);
        }
        None
    }

    /// A new leg to the sharer (a first one, or one after a drop): what is asked is said
    /// again on it, at the next [`Focus::poll`].
    pub fn restarted(&mut self) {
        self.sent = None;
        self.sent_at = None;
    }

    /// What is asked for, once decided (for the engine's account of itself).
    pub fn asked(&self) -> Option<Layer> {
        self.asked
    }
}

/// The sharer's side, per viewer per track: what the viewer asked for.
#[derive(Debug, Clone, Copy)]
pub struct Asked {
    seq: Newest,
    layer: Layer,
}

impl Default for Asked {
    fn default() -> Asked {
        Asked::new()
    }
}

impl Asked {
    /// A viewer that has said nothing yet gets the thumbnail (T goes to every capable
    /// member; the full stream to those who ask).
    pub fn new() -> Asked {
        Asked {
            seq: Newest::default(),
            layer: Layer::Thumb,
        }
    }

    /// A `want` arrived in control cell `seq`. Returns whether it was applied — newer than
    /// the last one applied on this leg — and so whether what is asked may have changed.
    pub fn apply(&mut self, seq: u64, layer: Layer) -> bool {
        let newer = self.seq.take(seq);
        if newer {
            self.layer = layer;
        }
        newer
    }

    /// A new leg to the viewer: its sequences start again. What it asked stands until it
    /// says otherwise (it says it again on the new leg at once).
    pub fn restarted(&mut self) {
        self.seq.restart();
    }

    /// Our share is over: what the viewer asked of it goes with it (its sequence stays).
    /// It asks afresh for the next share — its page's focus starts again at our track-on —
    /// and until it does, the next share is not opened on what it asked of this one.
    pub fn share_over(&mut self) {
        self.layer = Layer::Thumb;
    }

    pub fn layer(&self) -> Layer {
        self.layer
    }
}

/// The sharer's side, per viewer per track: what the viewer has been told it is served.
#[derive(Debug, Default, Clone, Copy)]
pub struct Served {
    sent: Option<(Layer, bool)>,
}

impl Served {
    /// What the viewer is served now (the Fan's `serving`). Returns it if it is to be sent:
    /// it changed, or the leg is new.
    pub fn update(&mut self, layer: Layer, reduced: bool) -> Option<(Layer, bool)> {
        let now = (layer, reduced);
        if self.sent == Some(now) {
            return None;
        }
        self.sent = Some(now);
        Some(now)
    }

    /// A new leg: say it again.
    pub fn restarted(&mut self) {
        self.sent = None;
    }
}

/// The viewer's side again: what a sharer says it serves us, in control-sequence order.
#[derive(Debug, Default, Clone, Copy)]
pub struct Told {
    seq: Newest,
    now: Option<(Layer, bool)>,
}

impl Told {
    /// A `serving` arrived in control cell `seq`. Returns what changed, for the shell
    /// (`GroupMediaEvent::Serving`); `None` for history or no change.
    pub fn apply(&mut self, seq: u64, layer: Layer, reduced: bool) -> Option<(Layer, bool)> {
        if !self.seq.take(seq) || self.now == Some((layer, reduced)) {
            return None;
        }
        self.now = Some((layer, reduced));
        self.now
    }

    pub fn restarted(&mut self) {
        self.seq.restart();
    }

    /// The share ended (`track_off`): the next one's `serving` is news, whatever it says.
    pub fn clear(&mut self) {
        self.now = None;
    }

    pub fn now(&self) -> Option<(Layer, bool)> {
        self.now
    }
}

#[cfg(test)]
mod tests;
