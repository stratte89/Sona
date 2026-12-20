//! The call of three of `group_recover_mesh`, with what `group_rejoin_tests` needs on top:
//! a member hanging up for real (its leave delivered, its legs gone at both ends), a
//! member that was rung and never answered, and a member coming back
//! through the path the call button takes once its audio is up (`group_rejoin::begin` and
//! its watch, `probe`).

use std::collections::HashMap;
use std::time::Duration;

use super::group_join::{install_group_call, GroupSetup};
use super::group_recover::{peer_left, Cadence};
use super::group_recover_mesh::*;
use super::group_rejoin::{begin, probe, Rejoin};
use super::group_seen::SeenCall;
use super::group_test_mesh::*;
use crate::call::system::switches_tests::a_group_call;
use crate::*;

impl Mesh {
    /// Device `k` hangs up — the real hang-up (`group_call_hangup_inner`): its engine stops,
    /// its legs end at both ends (the others' pumps see them go), and its leave reaches the
    /// others. `terminal_first`: the leave lands before the legs are seen to go.
    pub(crate) async fn leave(&self, k: usize, terminal_first: bool) {
        crate::call::group_end::group_call_hangup_inner(&self.nodes[k].dev.inner)
            .await
            .expect("hung up");
        if terminal_first {
            self.flush_controls(k).await;
        }
        self.legs_gone(k).await;
        if !terminal_first {
            self.flush_controls(k).await;
        }
    }

    /// `k`'s legs are gone at both ends; each other member's pump hears it (`PeerLeft`).
    pub(crate) async fn legs_gone(&self, k: usize) {
        let key_k = self.nodes[k].dev.key.clone();
        // (Another device of `k`'s own account never had a leg with it.)
        let others: Vec<usize> = (0..self.nodes.len())
            .filter(|&j| j != k && self.nodes[j].name != self.nodes[k].name)
            .collect();
        {
            let mut e = self.engines.lock().unwrap();
            for &j in &others {
                e.heard.remove(&pair(j, k));
                e.legs.remove(&(j, key_k.clone()));
                e.legs.remove(&(k, self.nodes[j].dev.key.clone()));
            }
        }
        for j in others {
            let node = &self.nodes[j];
            let name = {
                let s = node.dev.inner.lock().await;
                let Some(call) = s.group_call.as_ref() else {
                    continue;
                };
                let name = call.connected.lock().unwrap().remove(&key_k);
                name
            };
            peer_left(
                &node.dev.inner,
                &node.dev.client,
                &self.g.ring.call_instance,
                &key_k,
                name,
            )
            .await;
        }
    }

    /// The call controls `k` queued (terminals go through the durable outbox), opened by
    /// the members they are for, and taken off the outbox.
    pub(crate) async fn flush_controls(&self, k: usize) {
        let dev = &self.nodes[k].dev;
        let due = dev.controls().await;
        {
            let mut s = dev.inner.lock().await;
            let settled: Vec<_> = due.iter().map(|e| (e.clone(), true)).collect();
            s.history.call_outbox_settle(&settled, now_secs());
        }
        for envelope in due {
            let envelope = serde_json::to_value(&envelope).unwrap();
            let to = envelope["to"].as_str().unwrap_or_default().to_string();
            for (j, other) in self.nodes.iter().enumerate() {
                if j != k && other.reads(&to).await {
                    self.deliver(j, envelope.clone()).await;
                }
            }
        }
    }

    /// Device `k` was never in the call: it was rung (Alice's offer, and the other member's
    /// as it joined) and has not answered. Its pairs are torn down at both ends as if they
    /// never were; each other member holds, as a pair's owner, the unused room it offered
    /// `k` when it rang or joined. Returns the ring's offers, by sender index, as `k` got
    /// them.
    pub(crate) async fn unrung(&self, k: usize) -> HashMap<usize, Ticket> {
        let key_k = self.nodes[k].dev.key.clone();
        let name_k = self.nodes[k].name.clone();
        let gc = self.nodes[k].dev.inner.lock().await.group_call.take();
        drop(gc);
        {
            let mut e = self.engines.lock().unwrap();
            for j in (0..self.nodes.len()).filter(|&j| j != k) {
                e.heard.remove(&pair(j, k));
                e.legs.remove(&(j, key_k.clone()));
                e.legs.remove(&(k, self.nodes[j].dev.key.clone()));
            }
        }
        let mut offers = HashMap::new();
        for j in (0..self.nodes.len()).filter(|&j| j != k) {
            let node = &self.nodes[j];
            let room = ticket();
            let mut s = node.dev.inner.lock().await;
            // (Another member that is not in the call either: nothing to tear down there.)
            let Some(call) = s.group_call.as_mut() else {
                continue;
            };
            call.connected.lock().unwrap().remove(&key_k);
            call.legs_added.remove(&key_k);
            call.leg_rooms.remove(&key_k);
            if node.dev.key < key_k {
                call.my_tickets.insert(name_k.clone(), room.clone());
            } else {
                call.my_tickets.remove(&name_k);
            }
            offers.insert(j, room);
        }
        offers
    }

    /// `k` is rung: every other member's offer, as its delivery loop hands them over.
    pub(crate) async fn ring(&self, k: usize, offers: &HashMap<usize, Ticket>) {
        for (&j, room) in offers {
            let from = &self.nodes[j];
            self.nodes[k]
                .dev
                .deliver(offer(
                    &self.g.group_id,
                    &self.g.ring,
                    &from.name,
                    &from.dev.key,
                    room,
                ))
                .await;
        }
        assert!(
            self.nodes[k]
                .dev
                .inner
                .lock()
                .await
                .group_incoming
                .is_some(),
            "rung"
        );
    }

    /// What `k` believes of the group's call (`group_seen`), if it believes one runs.
    pub(crate) async fn seen(&self, k: usize) -> Option<SeenCall> {
        super::group_seen::running(&*self.nodes[k].dev.inner.lock().await, &self.g.group_id)
    }

    /// Device `k` presses the group's call button while it believes the call runs: as
    /// `group_rejoin::rejoin_group_call` after the audio — the call installed (a rejoin),
    /// then `begin`, and its watch running (its outcome: `true` = nobody was there).
    /// `tune`: change what it believes, or its watch's timings, first.
    pub(crate) async fn rejoin(
        &self,
        k: usize,
        cadence: Cadence,
        tune: impl FnOnce(&mut SeenCall, &mut Rejoin),
    ) -> tokio::task::JoinHandle<bool> {
        let node = &self.nodes[k];
        let mut seen = self.seen(k).await.expect("a running call is believed");
        let (leg_tx, legs) = tokio::sync::mpsc::unbounded_channel();
        *node.legs.lock().unwrap() = legs;
        let mut call = a_group_call("rejoin", crate::call::switches::CallMedia::inert());
        call.call_instance = seen.call_instance.clone();
        call.ring_id = seen.ring_id.clone();
        call.group_id = seen.group_id.clone();
        call.coordinator = seen.coordinator.clone();
        call.deadline = seen.deadline.unwrap_or(GroupRingDeadline {
            created_at: now_secs(),
            ring_expires_at: now_secs(),
            expires_at: now_secs(),
        });
        call.my_key = node.dev.key.clone();
        call.leg_tx = leg_tx;
        call.recover_cadence = cadence;
        let install = {
            let mut s = node.dev.inner.lock().await;
            let installed = install_group_call(&mut s, &node.dev.client, call, &GroupSetup::Rejoin)
                .unwrap_or_else(|e| panic!("not installed: {e}"));
            let rejoin = s.group_call.as_mut().unwrap().rejoin.as_mut().unwrap();
            // Pressed and installed in one step here: what it believed at the install is
            // `seen`, which the tune may change.
            rejoin.latest = None;
            tune(&mut seen, rejoin);
            installed.install
        };
        let instance = seen.call_instance.clone();
        begin(&node.dev.inner, &node.dev.client, &instance, seen).await;
        let (inner, client) = (node.dev.inner.clone(), node.dev.client.clone());
        tokio::spawn(async move { probe(&inner, &client, &instance, install).await })
    }

    /// Each pair of `k`'s back exactly once (the others untouched), both ends in the same
    /// room, every recovery over.
    /// And every pair's caps known both ways (`Mesh::caps_both_ways`).
    pub(crate) async fn rejoined(&self, k: usize) {
        self.back(Duration::from_secs(20)).await;
        self.recoveries_over(Duration::from_secs(15)).await;
        {
            let e = self.engines.lock().unwrap();
            for p in self.pairs() {
                let once = u32::from(p.0 == k || p.1 == k);
                assert_eq!(e.connects.get(&p).copied().unwrap_or(0), once, "{p:?}");
                let (i, j) = p;
                assert_eq!(
                    e.legs.get(&(i, self.nodes[j].dev.key.clone())),
                    e.legs.get(&(j, self.nodes[i].dev.key.clone())),
                    "{p:?} in two rooms"
                );
            }
        }
        self.caps_both_ways(Duration::from_secs(5)).await;
    }

    /// The index of the member who coordinates the call (Alice).
    pub(crate) fn alice(&self) -> usize {
        self.nodes.iter().position(|n| n.name == "alice").unwrap()
    }
}
