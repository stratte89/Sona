//! The call `group_recover_tests` runs in: three real accounts, each device with its own
//! stand-in relay (`test_relay`) — which is also its network — and the real offer handler,
//! recovery, joins, `peer_left` and `mark_heard`.
//!
//! What the media engine would do is played by [`Mesh::tick`]: it takes the legs each
//! device's shell hands its engine (the newest for a peer replaces one never heard, as
//! `run_group_call` does), and a pair is heard once both ends hold a leg into the same room
//! while both are online; a device going offline drops every pair it is heard in, at both
//! ends. What the relay's mailboxes would do is played too: what a device got out is opened
//! by its recipient — at once if that one is online, when it is back if not — and an offer
//! older than its lifetime is refused there by the real handler.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use super::group_recover::{mark_heard, peer_left, Cadence};
use super::group_signal::handle_group_answer_signal;
use super::group_test_mesh::Group;
use super::group_test_mesh::*;
use super::test_relay::Net;
use crate::call::system::switches_tests::a_group_call;
use crate::*;
use client_core::callstate::CALL_RING_TIMEOUT_SECS;
use client_core::groupcall::GroupLeg;

pub(crate) struct Node {
    pub(crate) name: String,
    /// Its device id in its account's roster ("0": the account's primary).
    pub(crate) device_id: String,
    pub(crate) dev: Device,
    /// The engine's leg feed: what the shell hands it.
    pub(crate) legs: StdMutex<tokio::sync::mpsc::UnboundedReceiver<GroupLeg>>,
    pub(crate) _stop: tokio::sync::watch::Sender<bool>,
}

#[derive(Default)]
pub(crate) struct Engines {
    /// (device, peer key) → the room (its key) of the leg it holds.
    pub(crate) legs: HashMap<(usize, String), String>,
    /// Pairs (smaller index first) heard right now.
    pub(crate) heard: HashSet<(usize, usize)>,
    /// Pairs that became heard, counted.
    pub(crate) connects: HashMap<(usize, usize), u32>,
    pub(crate) online: Vec<bool>,
    /// Got out, for a device that is offline: opened when it is back.
    pub(crate) mailbox: Vec<(usize, serde_json::Value)>,
    /// Envelopes that got out, by (from, to).
    pub(crate) sent: HashMap<(usize, usize), usize>,
    /// Posts taken off the relays and handed on (opened by their recipient, or queued).
    pub(crate) handled: usize,
    /// Pairs whose voice never meets, whatever room they share (the media path is broken).
    pub(crate) deaf: HashSet<(usize, usize)>,
    /// Devices whose engine takes its legs late: held here until [`Mesh::release`].
    pub(crate) slow: HashSet<usize>,
    pub(crate) held: Vec<(usize, GroupLeg)>,
}

pub(crate) struct Mesh {
    pub(crate) g: Group,
    /// By key, smallest first: 0 owns both its pairs, 2 neither.
    pub(crate) nodes: Vec<Node>,
    pub(crate) engines: StdMutex<Engines>,
}

/// A call of three, every pair heard in its first room, recovering at `cadence`.
pub(crate) async fn mesh(cadence: Cadence) -> std::sync::Arc<Mesh> {
    mesh_with(cadence, false).await
}

/// [`mesh`]; `strangers`: the two members other than Alice (who made the group) are not
/// each other's contacts — they know each other only as members of her group, and have
/// never linked a device (the relay holds no roster for them).
pub(crate) async fn mesh_with(cadence: Cadence, strangers: bool) -> std::sync::Arc<Mesh> {
    mesh_full(cadence, strangers, CALL_RING_TIMEOUT_SECS).await
}

/// [`mesh_with`], Alice's ring running out in `ring_left` seconds (its signal 15 s after).
pub(crate) async fn mesh_full(
    cadence: Cadence,
    strangers: bool,
    ring_left: u64,
) -> std::sync::Arc<Mesh> {
    mesh_of(3, cadence, strangers, ring_left).await
}

/// [`mesh_full`] with `n` members (Alice, Bob, Carol, Dave, …; at most 4).
pub(crate) async fn mesh_of(
    n: usize,
    cadence: Cadence,
    strangers: bool,
    ring_left: u64,
) -> std::sync::Arc<Mesh> {
    mesh_of_with(n, cadence, strangers, ring_left, None).await
}

/// [`mesh_of`]; `sibling`: that member's account has a second device — linked, the last
/// node, not in the call — known to everyone through the account's verified roster (every
/// device has a session with it, its own primary too), and every device on a multi-device
/// relay.
pub(crate) async fn mesh_of_with(
    n: usize,
    cadence: Cadence,
    strangers: bool,
    ring_left: u64,
    sibling: Option<&str>,
) -> std::sync::Arc<Mesh> {
    let mut accounts: Vec<_> = ["alice", "bob", "carol", "dave"][..n]
        .iter()
        .map(|name| (name.to_string(), account(name)))
        .collect();
    accounts.sort_by_key(|(_, a)| a.ratchet_ref().identity_key());
    if let Some(name) = sibling {
        accounts.push((name.to_string(), account(name)));
    }
    let all = accounts.len();
    // Sessions both ways: the smaller key opens one, and its first message, opened, opens
    // the way back (`Node::hello`).
    for i in 0..all {
        for j in (i + 1)..all {
            let bundle = accounts[j].1.ratchet().create_bundle();
            accounts[i].1.ratchet().establish_outbound(&bundle).unwrap();
        }
    }
    let alice = &accounts.iter().find(|(n, _)| n == "alice").unwrap().1;
    let others: Vec<(String, String)> = accounts[..n]
        .iter()
        .filter(|(n, _)| n != "alice")
        .map(|(n, a)| (n.clone(), a.ratchet_ref().identity_key()))
        .collect();
    let others: Vec<(&str, &str)> = others
        .iter()
        .map(|(n, k)| (n.as_str(), k.as_str()))
        .collect();
    let g = group_with(alice, &others, ring_left);
    // The sibling's account: its primary (a member) and the linked device, by key.
    let linked = sibling.map(|name| {
        let primary = accounts[..n]
            .iter()
            .find(|(m, _)| m == name)
            .expect("the sibling's account is a member")
            .1
            .ratchet_ref()
            .identity_key();
        let id = client_core::callstate::random_call_id();
        (
            name,
            primary,
            id,
            accounts[n].1.ratchet_ref().identity_key(),
        )
    });
    let mut nodes = Vec::new();
    for (index, (name, account)) in accounts.into_iter().enumerate() {
        let key = account.ratchet_ref().identity_key();
        let me = name.clone();
        let dev = device_knowing(&g, account, &key, |other| {
            !strangers || me == "alice" || other == "alice"
        });
        dev.asked.admit_joins();
        let device_id = if index == n {
            linked.as_ref().map(|l| l.2.clone()).unwrap_or_default()
        } else {
            client_core::PRIMARY_DEVICE_ID.to_string()
        };
        if let Some((owner, primary, id, second)) = &linked {
            let roster = |id: &str, key: &str| client_core::history::RosterDevice {
                device_id: id.into(),
                identity_key: key.into(),
                signing_key: String::new(),
            };
            let mut s = dev.inner.lock().await;
            s.multi_device = true;
            s.history
                .pin_roster(
                    owner,
                    1,
                    1,
                    primary,
                    vec![
                        roster(client_core::PRIMARY_DEVICE_ID, primary),
                        roster(id, second),
                    ],
                )
                .unwrap();
            if name == *owner {
                s.history.set_self_primary_key(primary);
                if index == n {
                    s.history.set_self_device(id, false);
                }
            }
        }
        let (leg_tx, legs) = tokio::sync::mpsc::unbounded_channel();
        let (stop, _) = tokio::sync::watch::channel(false);
        if index == n {
            // Not in the call.
            nodes.push(Node {
                name,
                device_id,
                dev,
                legs: StdMutex::new(legs),
                _stop: stop,
            });
            continue;
        }
        let mut call = a_group_call("ring", crate::call::switches::CallMedia::inert());
        call.call_instance = g.ring.call_instance.clone();
        call.ring_id = g.ring.ring_id.clone();
        call.group_id = g.group_id.clone();
        call.coordinator = g.ring.coordinator.clone();
        call.deadline = g.ring.deadline;
        call.my_key = key;
        call.leg_tx = leg_tx;
        call.stop = stop.clone();
        call.recover_cadence = cadence;
        dev.inner.lock().await.group_call = Some(call);
        nodes.push(Node {
            name,
            device_id,
            dev,
            legs: StdMutex::new(legs),
            _stop: stop,
        });
    }
    for i in 0..all {
        for j in (i + 1)..all {
            nodes[i].hello(&nodes[j]).await;
        }
    }
    let mesh = Mesh {
        g,
        nodes,
        engines: StdMutex::new(Engines {
            online: vec![true; all],
            ..Default::default()
        }),
    };
    // Every pair in its first room, heard: the call before anything dropped.
    for (i, j) in mesh.pairs().into_iter().filter(|&(_, j)| j < n) {
        {
            let room = ticket();
            for (me, them) in [(i, j), (j, i)] {
                let peer = mesh.nodes[them].dev.key.clone();
                {
                    let mut s = mesh.nodes[me].dev.inner.lock().await;
                    let call = s.group_call.as_mut().unwrap();
                    // What the ring's offers said, both ways (each member offers each other).
                    call.peer_caps
                        .learn(&peer, &client_core::groupshare::local_group_caps());
                    call.legs_added.insert(peer.clone());
                    call.used_call_ids.insert(room.0.clone());
                    if me == i {
                        call.my_tickets
                            .insert(mesh.nodes[j].name.clone(), room.clone());
                    } else {
                        call.leg_rooms.insert(peer.clone(), 0);
                    }
                }
                // As the media pump does when the pair is first heard.
                mark_heard(
                    &mut *mesh.nodes[me].dev.inner.lock().await,
                    &mesh.g.ring.call_instance,
                    &peer,
                );
                mesh.engines
                    .lock()
                    .unwrap()
                    .legs
                    .insert((me, peer), room.1.clone());
            }
            mesh.engines.lock().unwrap().heard.insert((i, j));
        }
    }
    let mesh = std::sync::Arc::new(mesh);
    let driver = std::sync::Arc::downgrade(&mesh);
    tokio::spawn(async move {
        while let Some(mesh) = driver.upgrade() {
            mesh.tick().await;
            drop(mesh);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    mesh
}

impl Node {
    /// A first message to `other`, opened by it: sessions both ways.
    pub(crate) async fn hello(&self, other: &Node) {
        let envelope = {
            let mut s = self.dev.inner.lock().await;
            let account = s.account.as_mut().unwrap();
            let contact = contact_for(&other.name, &other.dev.key);
            self.dev
                .client
                .prepare_message(account, &contact, "hello")
                .unwrap()
                .envelope
        };
        assert!(other.dev.open(&envelope).await.is_some(), "the hello");
    }

    /// Whether this device reads the mailbox `to`.
    pub(crate) async fn reads(&self, to: &str) -> bool {
        // A locked device reads nothing.
        let Some(mine) = ({
            let s = self.dev.inner.lock().await;
            s.account.as_ref().map(|a| a.identity_hash())
        }) else {
            return false;
        };
        to == mine.as_str()
            || self
                .dev
                .client
                .device_mailbox(&self.name, &self.device_id)
                .ok()
                .as_deref()
                == Some(to)
    }
}

impl Mesh {
    /// Every pair of the call, by index (smaller first).
    pub(crate) fn pairs(&self) -> Vec<(usize, usize)> {
        let n = self.nodes.len();
        (0..n)
            .flat_map(|i| ((i + 1)..n).map(move |j| (i, j)))
            .collect()
    }

    /// One step of the engines and the mailboxes.
    pub(crate) async fn tick(&self) {
        // The legs each shell handed its engine.
        for (me, node) in self.nodes.iter().enumerate() {
            let mut legs = Vec::new();
            while let Ok(leg) = node.legs.lock().unwrap().try_recv() {
                legs.push(leg);
            }
            let mut e = self.engines.lock().unwrap();
            if e.slow.contains(&me) {
                e.held.extend(legs.into_iter().map(|leg| (me, leg)));
                continue;
            }
            for leg in legs {
                let them = self.index(&leg.peer_key);
                if e.heard.contains(&pair(me, them)) {
                    continue; // heard where it is: the newcomer is dropped
                }
                e.legs.insert((me, leg.peer_key), leg.key_b64);
            }
        }
        // Pairs in the same room, both online: heard.
        let mut now_heard = Vec::new();
        {
            let mut e = self.engines.lock().unwrap();
            for (i, j) in self.pairs() {
                let (ki, kj) = (&self.nodes[i].dev.key, &self.nodes[j].dev.key);
                let room = e.legs.get(&(i, kj.clone()));
                let same = room.is_some() && room == e.legs.get(&(j, ki.clone()));
                let deaf = e.deaf.contains(&(i, j));
                if same && !deaf && e.online[i] && e.online[j] && e.heard.insert((i, j)) {
                    *e.connects.entry((i, j)).or_insert(0) += 1;
                    now_heard.push((i, j));
                }
            }
        }
        for (i, j) in now_heard {
            for (me, them) in [(i, j), (j, i)] {
                mark_heard(
                    &mut *self.nodes[me].dev.inner.lock().await,
                    &self.g.ring.call_instance,
                    &self.nodes[them].dev.key,
                );
            }
        }
        // What got out, to whom it is for.
        let mut deliveries = Vec::new();
        let mut taken = 0;
        for (from, node) in self.nodes.iter().enumerate() {
            for envelope in node.dev.take_posted() {
                taken += 1;
                let to = envelope["to"].as_str().unwrap_or_default().to_string();
                for (k, other) in self.nodes.iter().enumerate() {
                    if other.reads(&to).await {
                        let mut e = self.engines.lock().unwrap();
                        *e.sent.entry((from, k)).or_insert(0) += 1;
                        if e.online[k] {
                            deliveries.push((k, envelope.clone()));
                        } else {
                            e.mailbox.push((k, envelope.clone()));
                        }
                    }
                }
            }
        }
        for (k, envelope) in deliveries {
            self.deliver(k, envelope).await;
        }
        self.engines.lock().unwrap().handled += taken;
    }

    pub(crate) async fn deliver(&self, k: usize, envelope: serde_json::Value) {
        let dev = &self.nodes[k].dev;
        let envelope: client_core::Envelope = serde_json::from_value(envelope).unwrap();
        let Some(event) = dev.open(&envelope).await else {
            return;
        };
        // The delivery loop's attribution quarantine (`attr_heal`), its KT re-resolve
        // played by `kt_resolve`.
        let held = crate::attr_heal::quarantine(&mut *dev.inner.lock().await, &event);
        if let Some(resolve) = held {
            if let Some(username) = resolve {
                self.kt_resolve(k, &username).await;
            }
            return;
        }
        if matches!(event, InboundEvent::GroupCallOfferedV2 { .. }) {
            dev.deliver(event).await;
        } else if matches!(event, InboundEvent::SelfCallTerminalV2 { .. }) {
            // From another device of the account (`group_takeover`).
            super::self_signal::handle_self_call_terminal(&dev.inner, event).await;
        } else {
            handle_group_answer_signal(&dev.inner, &dev.client, event).await;
        }
    }

    /// The relay's key transparency, as `attr_heal::resolve_attr_and_replay` asks it about
    /// `username` from device `k`: these accounts never linked a device, so the relay
    /// holds no roster and the binding is the one device. A name the call does not have is
    /// not found (its events stay held). Then the replay, as after a real resolve.
    pub(crate) async fn kt_resolve(&self, k: usize, username: &str) {
        let dev = &self.nodes[k].dev;
        let replay = {
            let mut s = dev.inner.lock().await;
            s.attr_inflight.remove(username);
            let Some(bound) = self.nodes.iter().find(|n| n.name == username) else {
                return;
            };
            let events = s.pending_attr.remove(username).unwrap_or_default();
            let resolved = client_core::multidevice::ResolvedDevices {
                primary_key: bound.dev.key.clone(),
                roster_seq: None,
                devices: vec![client_core::history::RosterDevice {
                    device_id: client_core::PRIMARY_DEVICE_ID.into(),
                    identity_key: bound.dev.key.clone(),
                    signing_key: String::new(),
                }],
            };
            let update = client_core::multidevice::RosterUpdate::Absent {
                primary_key: bound.dev.key.clone(),
                binding_seq: 1,
            };
            s.history
                .apply_resolved(username, &resolved, &update)
                .unwrap();
            crate::attr_heal::replay_resolved(&mut s, username, events, &resolved)
        };
        crate::attr_heal::finish_replay(&dev.inner, &dev.client, replay).await;
    }

    /// Device `k` never asks for a room (its wait for the owner's outlasts the test): what
    /// brings a pair back is then the owner's doing alone.
    pub(crate) async fn never_asks(&self, k: usize) {
        let mut s = self.nodes[k].dev.inner.lock().await;
        s.group_call.as_mut().unwrap().recover_cadence.again = Duration::from_secs(3600);
    }

    /// Device `k`'s engine is slow to take its legs: they wait until [`Mesh::release`].
    pub(crate) fn slow(&self, k: usize) {
        self.engines.lock().unwrap().slow.insert(k);
    }

    /// Device `k`'s engine takes the legs it was handed.
    pub(crate) fn release(&self, k: usize) {
        let mut e = self.engines.lock().unwrap();
        e.slow.remove(&k);
        let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut e.held)
            .into_iter()
            .partition(|(at, _)| *at == k);
        e.held = rest;
        for (_, leg) in mine {
            e.legs.insert((k, leg.peer_key), leg.key_b64);
        }
    }

    /// Device `me`'s leg to `them` ends, unheard (its socket died): at its end only.
    pub(crate) async fn leg_ends(&self, me: usize, them: usize) {
        let peer = self.nodes[them].dev.key.clone();
        self.engines
            .lock()
            .unwrap()
            .legs
            .remove(&(me, peer.clone()));
        let node = &self.nodes[me];
        peer_left(
            &node.dev.inner,
            &node.dev.client,
            &self.g.ring.call_instance,
            &peer,
            None,
        )
        .await;
    }

    pub(crate) fn index(&self, key: &str) -> usize {
        self.nodes.iter().position(|n| n.dev.key == key).unwrap()
    }

    pub(crate) fn sent(&self) -> usize {
        self.engines.lock().unwrap().sent.values().sum()
    }

    /// Posts that have reached any relay, as they arrived.
    pub(crate) fn arrived(&self) -> usize {
        self.nodes
            .iter()
            .map(|n| {
                n.dev
                    .asked
                    .arrived
                    .load(std::sync::atomic::Ordering::SeqCst)
            })
            .sum()
    }

    pub(crate) async fn running(&self) -> usize {
        let mut running = 0;
        for node in &self.nodes {
            let s = node.dev.inner.lock().await;
            running += s.group_call.as_ref().map_or(0, |c| c.recovering.len());
        }
        running
    }

    /// Until every post that reached a relay has been handed on (bounded).
    pub(crate) async fn handed_on(&self, within: Duration) {
        let deadline = tokio::time::Instant::now() + within;
        while self.engines.lock().unwrap().handled < self.arrived() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "posts never handed on"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Device `k`'s network goes: nothing gets in or out, and every pair it is heard in
    /// drops — at both ends, as the engines' silence watch has it.
    pub(crate) async fn offline(&self, k: usize) {
        self.nodes[k].dev.asked.set_net(Net::Down);
        self.engines.lock().unwrap().online[k] = false;
        self.drop_pairs(|i, j| i == k || j == k).await;
    }

    /// The pairs `which` picks drop, at both ends.
    pub(crate) async fn drop_pairs(&self, which: impl Fn(usize, usize) -> bool) {
        let dropped: Vec<(usize, usize)> = {
            let mut e = self.engines.lock().unwrap();
            let dropped: Vec<_> = e
                .heard
                .iter()
                .copied()
                .filter(|&(i, j)| which(i, j))
                .collect();
            for &(i, j) in &dropped {
                e.heard.remove(&(i, j));
                e.legs.remove(&(i, self.nodes[j].dev.key.clone()));
                e.legs.remove(&(j, self.nodes[i].dev.key.clone()));
            }
            dropped
        };
        for (i, j) in dropped {
            for (me, them) in [(i, j), (j, i)] {
                let node = &self.nodes[me];
                let peer = &self.nodes[them].dev.key;
                // The media pump: out of the connected set, then what the drop leaves.
                let name = {
                    let s = node.dev.inner.lock().await;
                    let call = s.group_call.as_ref().unwrap();
                    let name = call.connected.lock().unwrap().remove(peer);
                    name
                };
                peer_left(
                    &node.dev.inner,
                    &node.dev.client,
                    &self.g.ring.call_instance,
                    peer,
                    name,
                )
                .await;
            }
        }
    }

    /// Device `k`'s network is back: what was posted to it meanwhile comes in.
    pub(crate) async fn online(&self, k: usize) {
        self.nodes[k].dev.asked.set_net(Net::Up);
        let queued: Vec<_> = {
            let mut e = self.engines.lock().unwrap();
            e.online[k] = true;
            let (mine, rest) = std::mem::take(&mut e.mailbox)
                .into_iter()
                .partition(|(to, _)| *to == k);
            e.mailbox = rest;
            mine
        };
        for (_, envelope) in queued {
            self.deliver(k, envelope).await;
        }
    }

    /// Until every pair is heard again, and every shell knows it (bounded).
    pub(crate) async fn back(&self, within: Duration) {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let heard = self.engines.lock().unwrap().heard.len() == self.pairs().len();
            let mut known = true;
            for (k, node) in self.nodes.iter().enumerate() {
                let s = node.dev.inner.lock().await;
                let connected = s.group_call.as_ref().unwrap().connected.clone();
                let connected = connected.lock().unwrap();
                known &= self
                    .nodes
                    .iter()
                    .enumerate()
                    .all(|(j, other)| j == k || connected.contains_key(&other.dev.key));
            }
            if heard && known {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the pairs never came back: heard {:?}",
                self.engines.lock().unwrap().heard
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Every device in the call knows that every other one can see shares (`gshare1`), as
    /// the ring left them (`mesh_full`) — after a recovery or a return too: a device that
    /// does not know it sends that member nothing but voice, so its share reaches only some
    /// (seen on real app instances). Waits for what is still on its way (bounded). With
    /// group sharing off nobody advertises anything, and nothing is asserted.
    pub(crate) async fn caps_both_ways(&self, within: Duration) {
        use client_core::groupshare::{local_group_caps, supports_group_share};
        if !supports_group_share(&local_group_caps()) {
            return;
        }
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let mut unknown = Vec::new();
            for (i, node) in self.nodes.iter().enumerate() {
                let s = node.dev.inner.lock().await;
                let Some(call) = s.group_call.as_ref() else {
                    continue;
                };
                for (j, other) in self.nodes.iter().enumerate() {
                    if i != j && !call.peer_caps.group_share(&other.dev.key) {
                        unknown.push((i, j));
                    }
                }
            }
            if unknown.is_empty() {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "caps not known (device, of whom): {unknown:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Until no recovery runs on any device (bounded).
    pub(crate) async fn recoveries_over(&self, within: Duration) {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            if self.running().await == 0 {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "recovery still running"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Each dropped pair back once, both ends in the same room, every recovery over — and
    /// nothing begun once the shells knew the pairs were back (`back`).
    ///
    /// A round checks the pair and seals its offer under one lock and posts it at once, but
    /// a post takes its time: one checked a moment before the pair was heard can reach the
    /// relay a moment after. So what may still arrive is one offer per recovery running at
    /// that moment, and no more — a round that finds the pair heard ends. Counted as posts
    /// arrive at the relays, not as the test's mailbox hands them on (that lag once read as
    /// an offer sent after the pair was back, on a slow Windows runner). Whatever did
    /// arrive is handed on before the pairs are checked again: it changed nothing.
    pub(crate) async fn settled(&self, dropped: &[(usize, usize)]) {
        let (arrived, running) = (self.arrived(), self.running().await);
        self.recoveries_over(Duration::from_secs(10)).await;
        self.handed_on(Duration::from_secs(10)).await;
        let late = self.arrived() - arrived;
        // With group sharing on, the member who took an owner's room back owes it one more
        // offer once the pair is heard: its caps (`group_offer::tell_caps`). That post can
        // land after the pairs are back too — at most one per dropped pair.
        let caps = if client_core::groupshare::supports_group_share(
            &client_core::groupshare::local_group_caps(),
        ) {
            dropped.len()
        } else {
            0
        };
        assert!(
            late <= running + caps,
            "{late} offers reached a relay after the pairs were back, with {running} \
             recoveries running then and {caps} caps offers owed"
        );
        {
            let e = self.engines.lock().unwrap();
            for p in self.pairs() {
                let once = u32::from(dropped.contains(&p));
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
}

pub(crate) fn pair(a: usize, b: usize) -> (usize, usize) {
    (a.min(b), a.max(b))
}
