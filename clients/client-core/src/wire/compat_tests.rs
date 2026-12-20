//! Wire compatibility of the group-call offer's `caps` with clients already in the field.
//!
//! A group call mixes versions: a v0.1.68 member stays in the mesh with members that
//! advertise `gshare1`, and must behave exactly as it does today. Its side of that is
//! fixed — it is the code it shipped with — so it is pinned here as a frozen copy rather
//! than reasoned about.

use serde::{Deserialize, Serialize};

use super::ChatPayload;
use crate::groupshare::{caps_for, supports_group_share};

/// `ChatPayload` as v0.1.68 shipped it (dd7a440), cut down to the variant at issue: same
/// tag, same renaming, same fields in the same order, no `deny_unknown_fields` (it never
/// had one). **Frozen — never edit it to follow the live type:** it stands for the clients
/// already installed, which will not change either.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum ChatPayloadV0168 {
    GroupCallOfferV2 {
        group_id: String,
        call_instance_id: String,
        ring_id: String,
        offer_id: String,
        call_id: String,
        key_b64: String,
        created_at: u64,
        ring_expires_at: u64,
        expires_at: u64,
        from: String,
        caller_device_id: String,
        coordinator_username: String,
        coordinator_identity_key: String,
        coordinator_device_id: String,
        coordinator_reply_to_mailbox: String,
        resume: bool,
    },
}

/// What `serde_json` made of [`offer`]`(caps_for(false))` at v0.1.68 (dd7a440), captured
/// from that commit's own `ChatPayload` before `caps` existed.
const V0168_BYTES: &str = concat!(
    r#"{"t":"group_call_offer_v2","group_id":"g-1","#,
    r#""call_instance_id":"11111111111111111111111111111111","#,
    r#""ring_id":"44444444444444444444444444444444","#,
    r#""offer_id":"22222222222222222222222222222222","#,
    r#""call_id":"cccccccccccccccccccccccccccccccc","key_b64":"k","#,
    r#""created_at":1800000000,"ring_expires_at":1800000045,"expires_at":1800000060,"#,
    r#""from":"alice","caller_device_id":"0","coordinator_username":"alice","#,
    r#""coordinator_identity_key":"key","coordinator_device_id":"0","#,
    r#""coordinator_reply_to_mailbox":"#,
    r#""bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","#,
    r#""resume":true}"#
);

/// One offer, as the live type builds it with these caps.
fn offer(caps: Vec<String>) -> ChatPayload {
    ChatPayload::GroupCallOfferV2 {
        group_id: "g-1".into(),
        call_instance_id: "1".repeat(32),
        ring_id: "4".repeat(32),
        offer_id: "2".repeat(32),
        call_id: "c".repeat(32),
        key_b64: "k".into(),
        created_at: 1_800_000_000,
        ring_expires_at: 1_800_000_045,
        expires_at: 1_800_000_060,
        from: "alice".into(),
        caller_device_id: "0".into(),
        coordinator_username: "alice".into(),
        coordinator_identity_key: "key".into(),
        coordinator_device_id: "0".into(),
        coordinator_reply_to_mailbox: "b".repeat(64),
        resume: true,
        caps,
    }
}

/// The same offer, as a v0.1.68 client holds it.
fn frozen() -> ChatPayloadV0168 {
    ChatPayloadV0168::GroupCallOfferV2 {
        group_id: "g-1".into(),
        call_instance_id: "1".repeat(32),
        ring_id: "4".repeat(32),
        offer_id: "2".repeat(32),
        call_id: "c".repeat(32),
        key_b64: "k".into(),
        created_at: 1_800_000_000,
        ring_expires_at: 1_800_000_045,
        expires_at: 1_800_000_060,
        from: "alice".into(),
        caller_device_id: "0".into(),
        coordinator_username: "alice".into(),
        coordinator_identity_key: "key".into(),
        coordinator_device_id: "0".into(),
        coordinator_reply_to_mailbox: "b".repeat(64),
        resume: true,
    }
}

/// (a) A v0.1.68 member reads an offer from a member advertising `gshare1` — the same
/// parse its delivery loop does (`serde_json::from_slice::<ChatPayload>`) — gets every
/// field it knows, and ignores `caps`. Failing to parse would have been worse than
/// ignoring: the offer would be acked away and that pair would never get a leg.
#[test]
fn a_v0_1_68_member_reads_an_offer_with_caps_and_ignores_them() {
    let sent = serde_json::to_vec(&offer(caps_for(true))).unwrap();
    assert!(
        String::from_utf8_lossy(&sent).contains(r#""caps":["gshare1"]"#),
        "the caps really are on the wire"
    );
    let read: ChatPayloadV0168 = serde_json::from_slice(&sent).expect("an old client parses it");
    assert_eq!(read, frozen());
}

/// (b) An offer from a v0.1.68 member reads here as one that advertises nothing: voice
/// only, with every other field as sent.
#[test]
fn a_v0_1_68_members_offer_reads_as_voice_only() {
    let sent = serde_json::to_vec(&frozen()).unwrap();
    let read: ChatPayload = serde_json::from_slice(&sent).expect("parses");
    let ChatPayload::GroupCallOfferV2 { caps, .. } = &read else {
        panic!("not an offer: {read:?}")
    };
    assert!(caps.is_empty());
    assert!(!supports_group_share(caps));
    assert_eq!(
        serde_json::to_value(&read).unwrap(),
        serde_json::to_value(offer(Vec::new())).unwrap()
    );
}

/// (c) With the switch off this device's offers are v0.1.68's offers, byte for byte —
/// against the bytes that commit produced, not merely against the frozen copy — so
/// turning the feature off is the same as never having shipped it: the plaintext that
/// `seal_payload_to` pads and seals (`serde_json::to_vec` of the payload) is identical,
/// and with it the padding bucket and so the ciphertext's length.
#[test]
fn with_the_switch_off_the_offer_is_v0_1_68s_bytes() {
    let off = serde_json::to_string(&offer(caps_for(false))).unwrap();
    assert_eq!(off, V0168_BYTES);
    assert_eq!(serde_json::to_string(&frozen()).unwrap(), V0168_BYTES);
    // On, the only difference is the one field at the end.
    let on = serde_json::to_string(&offer(caps_for(true))).unwrap();
    assert_eq!(
        on,
        format!(
            "{},\"caps\":[\"gshare1\"]}}",
            V0168_BYTES.strip_suffix('}').unwrap()
        )
    );
}

/// Any later cap, or several, is just as invisible to a v0.1.68 member, and is kept here.
#[test]
fn caps_this_version_does_not_know_still_parse_both_ways() {
    let future = vec!["gshare1".to_string(), "gshare2".to_string()];
    let sent = serde_json::to_vec(&offer(future.clone())).unwrap();
    assert_eq!(
        serde_json::from_slice::<ChatPayloadV0168>(&sent).unwrap(),
        frozen()
    );
    let read: ChatPayload = serde_json::from_slice(&sent).unwrap();
    assert!(matches!(read, ChatPayload::GroupCallOfferV2 { caps, .. } if caps == future));
}
