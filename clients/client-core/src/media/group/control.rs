//! What a group leg says on its control track beyond a 1:1 call's, and the gate it says it
//! through.
//!
//! **Two messages** ([`ControlMsg::Want`], [`ControlMsg::Serving`]), on the pair's control
//! track like `track_on` / `track_off`, sealed and padded the same way (a control cell's
//! size never varies, so the relay cannot tell one from another):
//!
//! * `{"t":"want","k":2,"l":L}` — viewer → sharer: send me `L` of track `k`. Applied by
//!   the sharer only if its control sequence is above the last `want` it applied for that
//!   track on this leg (see `want::Asked`); the sequence starts again with a new leg.
//! * `{"t":"serving","k":2,"l":L,"r":true?}` — sharer → viewer: this is what you get of
//!   `k`; `r` (left out when false): the thumbnail although you asked for the full stream.
//!   Applied in control-sequence order too.
//!
//! **The layer on the wire** ([`wire`], [`from_wire`]): `0` nothing, `1` the thumbnail,
//! `2` the full stream — ordered by what it costs. Fixed for good: a value a client does
//! not know makes the whole message unreadable to it, and it drops the message, exactly
//! as an older client drops `want` itself.
//!
//! **The gate** ([`seal_for`]): every control cell the group engine sends goes through it,
//! and it refuses a peer that has not shown `gshare1` ([`LegCaps`]) — so a leg to a
//! member on an older version carries v1 voice frames only, and a group leg nobody shares
//! on carries nothing a voice leg does not (docs/PROTOCOL.md, group calls).

use crate::groupshare::api::Layer;
use crate::media::{ControlMsg, TrackSeal};
use crate::Result;

/// A [`Layer`] as `want`/`serving` carry it.
pub const fn wire(layer: Layer) -> u8 {
    match layer {
        Layer::None => 0,
        Layer::Thumb => 1,
        Layer::Full => 2,
    }
}

/// A layer read off the wire; `None` for a number this client does not know.
pub const fn from_wire(byte: u8) -> Option<Layer> {
    match byte {
        0 => Some(Layer::None),
        1 => Some(Layer::Thumb),
        2 => Some(Layer::Full),
        _ => None,
    }
}

/// serde for a [`Layer`] field of a control message: [`wire`]'s number.
pub(crate) mod layer_wire {
    use serde::{Deserialize, Deserializer, Serializer};

    use crate::groupshare::api::Layer;

    pub fn serialize<S: Serializer>(layer: &Layer, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u8(super::wire(*layer))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Layer, D::Error> {
        let byte = u8::deserialize(d)?;
        super::from_wire(byte)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown layer {byte}")))
    }
}

/// Whether the peer on a group leg may be sent anything beyond v1 voice frames.
///
/// It may once it has shown `gshare1`: advertised in one of its offers (the shell's
/// [`crate::groupshare::PeerCaps`], read live — caps are normally known before the leg is
/// handed over, but nothing may assume it), or proved on this leg by any control cell of
/// its that authenticated (a member without the engine never sends one: the voice-only
/// engine has no control track). Unknown is voice only.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LegCaps {
    offered: bool,
    proved: bool,
}

impl LegCaps {
    /// What the peer's offers say, as the shell knows it now
    /// (`PeerCaps::group_share(peer_key)`). Read again whenever it may have changed: a
    /// later offer from the same device replaces the earlier one.
    pub fn offered(&mut self, group_share: bool) {
        self.offered = group_share;
    }

    /// A control cell from the peer authenticated on this leg. Returns `true` the first
    /// time that is news — its offers had not said so — which is when the engine tells the
    /// shell (`GroupMediaEvent::Capable`).
    pub fn proved(&mut self) -> bool {
        let news = !self.proved && !self.offered;
        self.proved = true;
        news
    }

    /// May group-share control (and anything else beyond voice) go to this peer?
    pub fn capable(&self) -> bool {
        self.offered || self.proved
    }
}

/// The one way the group engine seals a control cell for a leg: `None`, and nothing
/// sealed, for a peer not [`LegCaps::capable`].
pub fn seal_for(caps: &LegCaps, msg: &ControlMsg, seal: &mut TrackSeal) -> Option<Result<Vec<u8>>> {
    caps.capable().then(|| msg.seal(seal))
}

#[cfg(test)]
mod tests;
