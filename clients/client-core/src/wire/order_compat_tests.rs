//! The place a self-sync copy names (`after`) against clients already in the field: a
//! v0.1.71 device of the same account reads a copy that names it, and a copy from a v0.1.71
//! device (naming nothing) reads here as one that names nothing. Group members never get
//! the field at all.

use serde::{Deserialize, Serialize};

use super::ChatPayload;
use crate::ReplyRef;

/// `ChatPayload::SelfText` as v0.1.71 shipped it (463957c): same tag, same renaming, same
/// fields, no `deny_unknown_fields`. **Frozen — it stands for the installed clients.**
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum ChatPayloadV0171 {
    SelfText {
        peer_key: String,
        #[serde(default)]
        peer_username: String,
        msg_id: String,
        body: String,
        ts: u64,
        #[serde(default)]
        reply: Option<ReplyRef>,
        #[serde(default)]
        expire_secs: Option<u64>,
        #[serde(default)]
        fwd: bool,
    },
}

fn copy(after: Option<&str>) -> ChatPayload {
    ChatPayload::SelfText {
        peer_key: "peer".into(),
        peer_username: "bob".into(),
        msg_id: "m2".into(),
        body: "hi".into(),
        ts: 1_800_000_000,
        reply: None,
        expire_secs: Some(0),
        fwd: false,
        after: after.map(str::to_string),
    }
}

fn frozen() -> ChatPayloadV0171 {
    ChatPayloadV0171::SelfText {
        peer_key: "peer".into(),
        peer_username: "bob".into(),
        msg_id: "m2".into(),
        body: "hi".into(),
        ts: 1_800_000_000,
        reply: None,
        expire_secs: Some(0),
        fwd: false,
    }
}

#[test]
fn a_v0_1_71_device_reads_a_copy_that_names_its_place() {
    let sent = serde_json::to_vec(&copy(Some("m1"))).unwrap();
    assert!(String::from_utf8_lossy(&sent).contains(r#""after":"m1""#));
    let read: ChatPayloadV0171 = serde_json::from_slice(&sent).expect("an old device parses it");
    assert_eq!(read, frozen());
}

#[test]
fn a_copy_from_a_v0_1_71_device_names_nothing() {
    let sent = serde_json::to_vec(&frozen()).unwrap();
    let read: ChatPayload = serde_json::from_slice(&sent).expect("parses");
    let ChatPayload::SelfText { after, .. } = &read else {
        panic!("not a copy: {read:?}")
    };
    assert_eq!(after, &None);
    // A copy that names nothing is exactly v0.1.71's bytes.
    assert_eq!(
        serde_json::to_string(&copy(None)).unwrap(),
        serde_json::to_string(&frozen()).unwrap()
    );
}

#[test]
fn what_group_members_get_has_no_place_in_it() {
    let text = ChatPayload::GroupText {
        group_id: "g".into(),
        body: "hi".into(),
        ts: 1_800_000_000,
        expire_secs: Some(0),
        reply: None,
        fwd: false,
        after: None,
    };
    assert!(!serde_json::to_string(&text).unwrap().contains("after"));
}
