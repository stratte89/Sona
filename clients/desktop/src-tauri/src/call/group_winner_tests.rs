//! Two devices of one account answer a group call's ring in the same moment: the
//! coordinator names one winner, and every copy of its word opens where it is delivered.
//! In the call of three of `group_recover_mesh` with Bob's account also on a linked device:
//! real accounts, roster and sessions, the real claim handler and real sealing.

use client_core::callstate::{CALL_RING_TIMEOUT_SECS, CALL_SIGNAL_TTL_SECS};

use super::group_recover::CADENCE;
use super::group_recover_mesh::*;
use super::group_signal::handle_group_answer_signal;
use crate::*;

/// The claim device `k` of the mesh sends when it presses Answer.
fn claim(mesh: &Mesh, k: usize) -> InboundEvent {
    let node = &mesh.nodes[k];
    InboundEvent::GroupCallAnswerClaimedV2 {
        sender_identity_key: node.dev.key.clone(),
        group_id: mesh.g.group_id.clone(),
        call_instance_id: mesh.g.ring.call_instance.clone(),
        ring_id: mesh.g.ring.ring_id.clone(),
        claim_nonce: client_core::callstate::random_call_id(),
        answering_device_id: node.device_id.clone(),
        reply_to_mailbox: mailbox(mesh, k),
        expires_at: now_secs() + CALL_SIGNAL_TTL_SECS,
    }
}

fn mailbox(mesh: &Mesh, k: usize) -> String {
    let node = &mesh.nodes[k];
    node.dev
        .client
        .device_mailbox(&node.name, &node.device_id)
        .unwrap()
}

/// The coordinator gets both claims, the first one's device winning. What it sends back —
/// to the claimant and to every other device of the account — must open at the device that
/// reads the mailbox it is posted to. It used to send the losing claimant's copy sealed to
/// the losing device but posted to the winner's mailbox: the winner could not open it and
/// warned of a desynced session ("could not be decrypted", once per run), every time.
#[tokio::test]
async fn both_devices_answering_at_once_get_words_they_can_open() {
    for first_linked in [false, true] {
        let mesh = mesh_of_with(3, CADENCE, false, CALL_RING_TIMEOUT_SECS, Some("bob")).await;
        let coordinator = mesh.nodes.iter().position(|n| n.name == "alice").unwrap();
        let primary = mesh
            .nodes
            .iter()
            .position(|n| n.name == "bob" && n.device_id == client_core::PRIMARY_DEVICE_ID)
            .unwrap();
        let linked = mesh.nodes.len() - 1;
        mesh.flush_controls(coordinator).await;
        let order = if first_linked {
            [linked, primary]
        } else {
            [primary, linked]
        };
        let dev = &mesh.nodes[coordinator].dev;
        for k in order {
            handle_group_answer_signal(&dev.inner, &dev.client, claim(&mesh, k)).await;
        }
        let sent = dev.controls().await;
        let mut delivered = 0;
        for envelope in &sent {
            let to = envelope.to.as_str();
            for k in [primary, linked] {
                // The one mailbox each drains (the mesh's linked device holds an account of
                // the same name, so `Node::reads` would give it the account's mailbox too).
                if mailbox(&mesh, k) != to {
                    continue;
                }
                delivered += 1;
                let opened = mesh.nodes[k].dev.open(envelope).await;
                assert!(
                    matches!(opened, Some(InboundEvent::GroupCallWinnerV2 { .. })),
                    "a word posted to {} ({}) does not open there (first: {})",
                    if k == primary {
                        "the primary"
                    } else {
                        "the linked device"
                    },
                    &to[..8],
                    if first_linked { "linked" } else { "primary" },
                );
            }
        }
        assert!(delivered >= 2, "both devices were told: {delivered} copies");
    }
}
