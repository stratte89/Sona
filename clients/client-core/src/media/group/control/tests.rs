use serde::{Deserialize, Serialize};

use super::*;
use crate::call::CallTicket;
use crate::media::{Track, TrackOpen};

/// `ControlMsg` exactly as v0.1.69 has it — frozen here, so that what an older member does
/// with the new messages is checked against the code it runs, not the code this build
/// runs. (The way `wire::compat_tests` froze the 0.1.68 offer.)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "t", rename_all = "snake_case")]
enum V0169 {
    TrackOn {
        track: u8,
    },
    TrackOff {
        track: u8,
    },
    KeyframeReq {
        track: u8,
    },
    Probe {
        n: u32,
    },
    ProbeAck {
        n: u32,
    },
    #[serde(rename = "va")]
    VideoAck {
        #[serde(rename = "k")]
        track: u8,
        #[serde(rename = "s", default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        #[serde(rename = "h", default, skip_serializing_if = "is_zero")]
        held_ms: u32,
        #[serde(rename = "v")]
        voice: u32,
        #[serde(rename = "l", default, skip_serializing_if = "Option::is_none")]
        lo: Option<i32>,
        #[serde(rename = "g", default, skip_serializing_if = "is_zero")]
        gap_ms: u32,
        #[serde(rename = "q", default, skip_serializing_if = "is_zero")]
        decode_queue: u32,
    },
}

fn is_zero(v: &u32) -> bool {
    *v == 0
}

/// v0.1.69's `ControlMsg::open`: open the cell, then read it — and its session loop keeps
/// only what reads (`if let Ok(msg) = ControlMsg::open(..)`).
fn open_as_v0169(open: &mut TrackOpen, wire: &[u8]) -> Result<V0169> {
    let msg = open
        .open_cell(wire)?
        .ok_or_else(|| crate::ClientError::Crypto("fragmented control cell".into()))?;
    serde_json::from_slice(&msg).map_err(|e| crate::ClientError::Crypto(e.to_string()))
}

fn want(layer: Layer) -> ControlMsg {
    ControlMsg::Want {
        track: Track::Screen as u8,
        layer,
    }
}

fn serving(layer: Layer, reduced: bool) -> ControlMsg {
    ControlMsg::Serving {
        track: Track::Screen as u8,
        layer,
        reduced,
    }
}

#[test]
fn the_layer_numbering_is_fixed() {
    assert_eq!(
        [Layer::None, Layer::Thumb, Layer::Full].map(wire),
        [0, 1, 2]
    );
    for layer in [Layer::None, Layer::Thumb, Layer::Full] {
        assert_eq!(from_wire(wire(layer)), Some(layer));
    }
    assert_eq!(from_wire(3), None);
    assert_eq!(from_wire(255), None);
}

#[test]
fn want_and_serving_look_like_this_on_the_wire() {
    let json = |m: &ControlMsg| String::from_utf8(serde_json::to_vec(m).unwrap()).unwrap();
    assert_eq!(json(&want(Layer::Full)), r#"{"t":"want","k":2,"l":2}"#);
    assert_eq!(json(&want(Layer::None)), r#"{"t":"want","k":2,"l":0}"#);
    assert_eq!(
        json(&serving(Layer::Thumb, false)),
        r#"{"t":"serving","k":2,"l":1}"#
    );
    assert_eq!(
        json(&serving(Layer::Thumb, true)),
        r#"{"t":"serving","k":2,"l":1,"r":true}"#
    );
    // A layer this client does not know: the message does not read at all.
    for unknown in [
        r#"{"t":"want","k":2,"l":3}"#,
        r#"{"t":"serving","k":2,"l":9,"r":true}"#,
        r#"{"t":"want","k":2}"#,
    ] {
        assert!(
            serde_json::from_str::<ControlMsg>(unknown).is_err(),
            "{unknown}"
        );
    }
}

#[test]
fn they_seal_to_a_control_cell_of_the_usual_size_and_open_again() {
    let t = CallTicket::mint();
    let mut seal = TrackSeal::derive(&t.key_b64, true, Track::Control).unwrap();
    let mut open = TrackOpen::derive_unordered(&t.key_b64, false, Track::Control).unwrap();
    let on = ControlMsg::TrackOn {
        track: Track::Screen as u8,
    }
    .seal(&mut seal)
    .unwrap();
    for msg in [
        want(Layer::None),
        want(Layer::Thumb),
        want(Layer::Full),
        serving(Layer::Full, false),
        serving(Layer::Thumb, true),
        serving(Layer::None, false),
    ] {
        let cell = msg.seal(&mut seal).unwrap();
        assert_eq!(cell.len(), on.len(), "{msg:?}: every control cell one size");
        assert_eq!(ControlMsg::open(&mut open, &cell).unwrap(), msg);
    }
}

/// What a member on v0.1.69 does with a `want` or a `serving` sent to it anyway (the gate
/// below never does): drops it, unread — and goes on reading the control track as before.
#[test]
fn an_older_member_drops_them_and_reads_what_follows() {
    let t = CallTicket::mint();
    let mut seal = TrackSeal::derive(&t.key_b64, true, Track::Control).unwrap();
    let mut old = TrackOpen::derive_unordered(&t.key_b64, false, Track::Control).unwrap();
    for msg in [want(Layer::Full), serving(Layer::Thumb, true)] {
        let cell = msg.seal(&mut seal).unwrap();
        assert!(
            open_as_v0169(&mut old, &cell).is_err(),
            "v0.1.69 read {msg:?}"
        );
    }
    let on = ControlMsg::TrackOn {
        track: Track::Screen as u8,
    }
    .seal(&mut seal)
    .unwrap();
    assert_eq!(
        open_as_v0169(&mut old, &on).unwrap(),
        V0169::TrackOn {
            track: Track::Screen as u8
        }
    );
}

/// Adding the two did not change a byte of any message v0.1.69 knows, either way round.
#[test]
fn the_messages_an_older_member_knows_are_unchanged() {
    let pairs = [
        (
            ControlMsg::TrackOn { track: 2 },
            V0169::TrackOn { track: 2 },
        ),
        (
            ControlMsg::TrackOff { track: 3 },
            V0169::TrackOff { track: 3 },
        ),
        (
            ControlMsg::KeyframeReq { track: 2 },
            V0169::KeyframeReq { track: 2 },
        ),
        (ControlMsg::Probe { n: 7 }, V0169::Probe { n: 7 }),
        (ControlMsg::ProbeAck { n: 7 }, V0169::ProbeAck { n: 7 }),
        (
            ControlMsg::VideoAck {
                track: 2,
                seq: Some(41),
                held_ms: 3,
                voice: 900,
                lo: Some(-12),
                gap_ms: 0,
                decode_queue: 5,
            },
            V0169::VideoAck {
                track: 2,
                seq: Some(41),
                held_ms: 3,
                voice: 900,
                lo: Some(-12),
                gap_ms: 0,
                decode_queue: 5,
            },
        ),
    ];
    for (new, old) in pairs {
        let bytes = serde_json::to_vec(&new).unwrap();
        assert_eq!(bytes, serde_json::to_vec(&old).unwrap(), "{new:?}");
        assert_eq!(serde_json::from_slice::<V0169>(&bytes).unwrap(), old);
        assert_eq!(serde_json::from_slice::<ControlMsg>(&bytes).unwrap(), new);
    }
}

#[test]
fn nothing_goes_to_a_peer_that_has_not_shown_the_capability() {
    let t = CallTicket::mint();
    let mut seal = TrackSeal::derive(&t.key_b64, true, Track::Control).unwrap();
    let mut caps = LegCaps::default();
    assert!(!caps.capable(), "unknown is voice only");
    assert!(seal_for(&caps, &want(Layer::Full), &mut seal).is_none());
    caps.offered(true);
    assert!(seal_for(&caps, &want(Layer::Full), &mut seal).is_some_and(|c| c.is_ok()));
    // A later offer from the same device may take it back ...
    caps.offered(false);
    assert!(seal_for(&caps, &want(Layer::Full), &mut seal).is_none());
    // ... but a control cell of its own on this leg proves it for the leg.
    assert!(caps.proved(), "news: its offers did not say so");
    assert!(!caps.proved(), "news once");
    assert!(seal_for(&caps, &serving(Layer::Thumb, false), &mut seal).is_some());
    let mut known = LegCaps::default();
    known.offered(true);
    assert!(!known.proved(), "no news: its offer said so");
}
