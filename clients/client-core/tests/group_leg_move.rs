//! A group pair moving to a newer room (`run_group_call`'s leg intake), through the real
//! relay: a leg its peer has never been heard on is replaced by the newer one — closed, and
//! never reported as the peer leaving — while a leg the peer is heard on is kept, and the
//! newcomer dropped.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use client_core::call::{AudioIo, CallTicket, CallWireEvent, SAMPLES_PER_FRAME};
use client_core::groupcall::{run_group_call, GroupCallEvent, GroupLeg, PeerGains};
use client_core::Client;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

mod common;
use common::spawn_relay;

/// A party that speaks a tone and adds up the energy of what it hears.
struct Party {
    phase: f32,
    heard: Arc<AtomicI64>,
}

impl AudioIo for Party {
    fn read_frame(&mut self, buf: &mut [i16; SAMPLES_PER_FRAME]) -> bool {
        for s in buf.iter_mut() {
            *s = (self.phase.sin() * 6000.0) as i16;
            self.phase += 2.0 * std::f32::consts::PI * 440.0 / 48_000.0;
        }
        true
    }
    fn write_frame(&mut self, frame: &[i16; SAMPLES_PER_FRAME]) {
        let energy: i64 = frame.iter().map(|s| (*s as i64).abs()).sum();
        self.heard.fetch_add(energy, Ordering::Relaxed);
    }
}

struct Engine {
    legs: UnboundedSender<GroupLeg>,
    events: UnboundedReceiver<GroupCallEvent>,
    heard: Arc<AtomicI64>,
    _stop: tokio::sync::watch::Sender<bool>,
}

fn engine() -> Engine {
    let (legs, legs_rx) = unbounded_channel();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let (events_tx, events) = unbounded_channel();
    let heard = Arc::new(AtomicI64::new(0));
    let party = Party {
        phase: 0.0,
        heard: heard.clone(),
    };
    tokio::spawn(run_group_call(
        legs_rx,
        party,
        stop_rx,
        Arc::new(AtomicBool::new(false)),
        PeerGains::default(),
        events_tx,
    ));
    Engine {
        legs,
        events,
        heard,
        _stop: stop,
    }
}

impl Engine {
    async fn leg(&self, client: &Client, room: &CallTicket, peer: &str, caller: bool) {
        let media = client.join_call_ws(&room.call_id).await.unwrap();
        self.legs
            .send(GroupLeg {
                peer_key: peer.into(),
                media,
                key_b64: room.key_b64.clone(),
                caller,
            })
            .unwrap();
    }

    async fn connected(&mut self, peer: &str) {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(10), self.events.recv())
                .await
                .expect("connected in time")
                .unwrap();
            match event {
                GroupCallEvent::PeerConnected { peer_key } if peer_key == peer => return,
                GroupCallEvent::PeerLeft { peer_key } => panic!("{peer_key} reported gone"),
                _ => {}
            }
        }
    }

    /// Every event so far must leave the peer in the call.
    fn never_reported_gone(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            assert!(
                !matches!(event, GroupCallEvent::PeerLeft { .. }),
                "{event:?}: a pair that moved, reported as gone"
            );
        }
    }
}

/// Until `room` holds nobody but whoever probes it (bounded): a leg the engine let go has
/// closed its socket. Each probe that finds somebody leaves again.
async fn emptied(client: &Client, room: &CallTicket) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let mut probe = client.join_call_ws(&room.call_id).await.unwrap();
        let peers = loop {
            match probe.next_event().await.unwrap() {
                CallWireEvent::Joined { peers, .. } => break peers,
                _ => continue,
            }
        };
        probe.close().await;
        if peers == 1 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "a leg the engine let go is still in its room"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Until `party` hears more than it has (bounded).
async fn still_hears(party: &Engine) {
    let before = party.heard.load(Ordering::Relaxed);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while party.heard.load(Ordering::Relaxed) <= before + 1_000_000 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the voice stopped: the leg it was heard on went"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_pair_moves_to_a_newer_room_only_while_its_peer_is_unheard() {
    let (base, ws, _state) = spawn_relay().await;
    let pinned = Client::fetch_kt_pubkey(&base, None).await.unwrap();
    let client = Client::new(&base, &ws, &pinned);
    let (mut alice, mut bob) = (engine(), engine());
    let (older, newer, newest) = (CallTicket::mint(), CallTicket::mint(), CallTicket::mint());

    // Alice waits in the older room, Bob never comes there; then both take the newer one.
    alice.leg(&client, &older, "bob", true).await;
    alice.leg(&client, &newer, "bob", true).await;
    bob.leg(&client, &newer, "alice", false).await;
    alice.connected("bob").await;
    bob.connected("alice").await;
    // The older leg is gone — and whatever happens in its room now is nothing to the call.
    emptied(&client, &older).await;
    alice.never_reported_gone();

    // A still newer room comes for a pair that is heard: it is not taken.
    alice.leg(&client, &newest, "bob", true).await;
    emptied(&client, &newest).await;
    still_hears(&bob).await;
    still_hears(&alice).await;
    alice.never_reported_gone();
    bob.never_reported_gone();
}
