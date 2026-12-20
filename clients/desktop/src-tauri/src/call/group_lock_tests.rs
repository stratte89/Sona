//! The vault locking during a group call, in the call of three of `group_recover_mesh`:
//! real accounts, real sealing, the real lock and terminal handlers.
//!
//! A lock drops the keys, and a member's closed legs read at the others as a drop, not a
//! leave: they waited out the recovery for a member who was not coming back. The lock now
//! leaves the call as the hang-up does, before the keys go.

use std::time::Duration;

use client_core::callstate::CALL_RING_TIMEOUT_SECS;

use super::group_recover::CADENCE;
use super::group_recover_mesh::*;
use crate::*;

#[tokio::test]
async fn a_member_locking_is_heard_as_leaving() {
    let mesh = mesh_of(3, CADENCE, false, CALL_RING_TIMEOUT_SECS).await;
    let bob = mesh.nodes.iter().position(|n| n.name == "bob").unwrap();
    do_lock(&mesh.nodes[bob].dev.inner).await;
    mesh.legs_gone(bob).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    for j in (0..3).filter(|&j| j != bob) {
        loop {
            let left = {
                let s = mesh.nodes[j].dev.inner.lock().await;
                let call = s.group_call.as_ref().expect("the others stay in the call");
                call.departed.contains("bob")
            };
            if left {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{}: bob's lock was never heard as his leaving",
                mesh.nodes[j].name
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let s = mesh.nodes[bob].dev.inner.lock().await;
    assert!(s.account.is_none() && s.group_call.is_none());
}

/// With the network gone (a relay that accepts and never answers, as over a path that died),
/// the lock neither waits on it nor leaves anything holding the session; once the network is
/// back the others hear the leave.
#[tokio::test]
async fn a_lock_with_the_network_gone_waits_on_nothing() {
    let mesh = mesh_of(3, CADENCE, false, CALL_RING_TIMEOUT_SECS).await;
    let bob = mesh.nodes.iter().position(|n| n.name == "bob").unwrap();
    let dev = &mesh.nodes[bob].dev;
    dev.asked.set_net(super::test_relay::Net::BlackHole);
    tokio::time::timeout(Duration::from_secs(2), do_lock(&dev.inner))
        .await
        .expect("the lock waited on the network");
    mesh.legs_gone(bob).await;
    for _ in 0..20 {
        tokio::time::timeout(Duration::from_millis(500), dev.inner.lock())
            .await
            .expect("something holds the session after the lock");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    dev.asked.set_net(super::test_relay::Net::Up);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    for j in (0..3).filter(|&j| j != bob) {
        while !mesh.nodes[j]
            .dev
            .inner
            .lock()
            .await
            .group_call
            .as_ref()
            .is_some_and(|c| c.departed.contains("bob"))
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{j} never heard bob leave"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// An unlock with the network gone finishes: its relay steps (capabilities, self-audit, key
/// top-up) run beside it, off the session lock (`cmd::unlock_steps`), so neither the unlock
/// nor any command after it waits on a request that is never answered.
#[tokio::test]
async fn an_unlock_with_the_network_gone_finishes() {
    // The unlock clears the device's locked-state generics: device state every test shares.
    let _device = crate::test_device::take().await;
    let mesh = mesh_of(3, CADENCE, false, CALL_RING_TIMEOUT_SECS).await;
    let bob = mesh.nodes.iter().position(|n| n.name == "bob").unwrap();
    let dev = &mesh.nodes[bob].dev;
    dev.asked.set_net(super::test_relay::Net::BlackHole);
    let mut s = dev.inner.lock().await;
    let account = s.account.take().unwrap();
    let bound = crate::cmd::setup::UNLOCK_STEP * 4 + Duration::from_secs(2);
    tokio::time::timeout(bound, install_unlocked_account(&dev.inner, &mut s, account))
        .await
        .expect("the unlock waited on the network")
        .expect("the unlock failed");
    assert!(s.account.is_some());
}
