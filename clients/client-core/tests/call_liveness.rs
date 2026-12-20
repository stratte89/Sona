//! A call whose path dies silently is noticed within seconds, on both ends.
//!
//! Before this, a call whose network went away said nothing for about half a minute on
//! QUIC — quinn's default idle timeout was the only thing listening — and nothing at all
//! on WebSocket, which had no read watchdog: the last frame stayed on screen and
//! "reconnecting…" never came (`internal/NOTES.md`, "Both can share at once", F1).
//!
//! What a healthy call always carries is the peer's voice: a frame every 20 ms whether the
//! peer is talking, silent or muted (a muted microphone sends encoded silence, CBR, never
//! nothing). So a session that has heard its peer and then hears nothing for
//! `media::PEER_SILENCE_DROP` ends, and the shell resumes the call. Each cut below is
//! made three seconds into a call that is flowing, and both ends must have ended within
//! [`DETECT_WITHIN`]:
//!
//! * the caller's network gone, both ways;
//! * only its uplink, or only its downlink;
//! * the relay gone for both (connections closed, new ones refused).
//!
//! And the other half: a quiet call — both muted, nothing said — for half a minute (and,
//! ignored, for three) is not a dead one; nor is a member alone in its room, waiting for
//! the other, which hears nothing from a peer because there is none. Bad links that are
//! not dead are in `call_liveness_lossy`.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use client_core::call::{CallTicket, CallWireEvent};

mod common;
#[path = "liveness/harness.rs"]
mod harness;
use harness::*;

/// The engine ends a session eight seconds after the last voice frame it heard; this is
/// that, plus room for a debug build on a loaded machine.
const DETECT_WITHIN: Duration = Duration::from_secs(11);
/// How long a cut is watched before it is called undetected. Past quinn's default 30 s
/// idle timeout, so a run of the old code says what it did rather than only that it did
/// not do this.
const WAIT: Duration = Duration::from_secs(40);

/// The end that can still hear, when only the downlink of the other end's QUIC path died:
/// the other end notices at 8 s and leaves — but its leave cannot reach the relay (quinn
/// holds a close behind a congestion window that no acknowledgement will ever reopen while
/// datagrams are queued, see `quicmedia::UPLINK_DEAD`), so this end goes on until its own
/// watchdog: 8 s after the last of the other end's voice, which its congestion window let
/// through for a few seconds after the cut. Measured 12.7–15.1 s.
const FAR_END_WITHIN: Duration = Duration::from_secs(17);

/// Cut the paths three seconds into a flowing call; how long each end took to notice.
async fn cut(via: [Via; 2], a_cut: u8, b_cut: u8, what: &str) {
    let far = if via[0] == Via::Quic && a_cut == DOWN_LOST {
        FAR_END_WITHIN
    } else {
        DETECT_WITHIN
    };
    let call = Call::up(via, false).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(call.a.running() && call.b.running(), "{what}: ended early");
    let at = Instant::now();
    call.a_path.set(a_cut);
    call.b_path.set(b_cut);
    call.both_end(at, WAIT).await;
    let (a, b) = (call.a.ended_after(at), call.b.ended_after(at));
    eprintln!(
        "{what} ({via:?}): caller ended after {} ({}), callee after {} ({})",
        secs(a),
        call.a.how(),
        secs(b),
        call.b.how()
    );
    call.hang_up();
    for (who, took, within) in [("caller", a, DETECT_WITHIN), ("callee", b, far)] {
        assert!(
            took.is_some_and(|d| d <= within),
            "{what} ({via:?}): the {who} noticed after {} — not within {within:?}",
            secs(took)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_gone_both_ways_is_noticed_on_quic() {
    cut(
        [Via::Quic, Via::Quic],
        BLACKHOLE,
        OPEN,
        "caller's network gone",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_gone_both_ways_is_noticed_on_websocket() {
    cut([Via::Ws, Via::Ws], BLACKHOLE, OPEN, "caller's network gone").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_uplink_is_noticed_on_quic() {
    cut(
        [Via::Quic, Via::Quic],
        UP_LOST,
        OPEN,
        "caller's uplink lost",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_uplink_is_noticed_on_websocket() {
    cut([Via::Ws, Via::Ws], UP_LOST, OPEN, "caller's uplink lost").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_downlink_is_noticed_on_quic() {
    cut(
        [Via::Quic, Via::Quic],
        DOWN_LOST,
        OPEN,
        "caller's downlink lost",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_downlink_is_noticed_on_websocket() {
    cut(
        [Via::Ws, Via::Ws],
        DOWN_LOST,
        OPEN,
        "caller's downlink lost",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relay_that_dies_is_noticed_on_quic() {
    cut([Via::Quic, Via::Quic], DEAD, DEAD, "relay gone").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relay_that_dies_is_noticed_on_websocket() {
    cut([Via::Ws, Via::Ws], DEAD, DEAD, "relay gone").await;
}

/// A change of network mid-call (Wi-Fi to cellular): the relay sees the client from a new
/// address. A call must not be left frozen: either it carries on — QUIC can follow a peer
/// that moves, and the relay lets it — with the peer's voice still arriving, or both ends
/// notice within [`DETECT_WITHIN`] and the shell resumes it.
async fn moved(via: [Via; 2]) {
    let call = Call::up(via, false).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let at = Instant::now();
    call.a_path.rebind();
    tokio::time::sleep(Duration::from_secs(4)).await;
    let heard = [&call.a, &call.b].map(|e| e.audio.heard.load(Ordering::Relaxed));
    call.both_end(at, Duration::from_secs(20)).await;
    let after = [&call.a, &call.b].map(|e| e.audio.heard.load(Ordering::Relaxed));
    let (a, b) = (call.a.ended_after(at), call.b.ended_after(at));
    eprintln!(
        "caller moved ({via:?}): caller {} ({}), callee {} ({}); frames heard in the 16 s \
         after the first 4: {} / {}",
        secs(a),
        call.a.how(),
        secs(b),
        call.b.how(),
        after[0] - heard[0],
        after[1] - heard[1]
    );
    let carried_on =
        a.is_none() && b.is_none() && after.iter().zip(heard).all(|(n, h)| n - h > 600);
    let noticed = [a, b].iter().all(|d| d.is_some_and(|d| d <= DETECT_WITHIN));
    call.hang_up();
    assert!(
        carried_on || noticed,
        "{via:?}: a move left the call neither carrying on nor ended"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_of_network_is_followed_or_noticed_on_quic() {
    moved([Via::Quic, Via::Quic]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_of_network_is_noticed_on_websocket() {
    moved([Via::Ws, Via::Ws]).await;
}

/// The relay's side of a dead QUIC member. QUIC takes the smaller of the two ends' idle
/// timeouts, so a client that asks for a short one is let go of by the relay that soon
/// too — and the peer is told `peer_left` then. That is what a peer from before this
/// round hears instead of a watchdog of its own (it has none), so a new client's dead
/// network reaches an old peer as a drop in about ten seconds, not thirty.
///
/// Both ends here are bare room legs, as an old client's session would hold them: no
/// voice, nothing but the transport's own keep-alives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_relay_lets_go_of_a_quic_member_whose_network_died() {
    let relay = Relay::start().await;
    let ticket = CallTicket::mint();
    let (a_path, b_path) = (Path::new(), Path::new());
    let a = relay.join(&ticket.call_id, Via::Quic, &a_path).await;
    let b = relay.join(&ticket.call_id, Via::Quic, &b_path).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let at = Instant::now();
    a_path.set(BLACKHOLE);
    // Each leg's own account of when it learned something final.
    let watch = |mut media: client_core::call::CallMedia| {
        tokio::spawn(async move {
            loop {
                match tokio::time::timeout(WAIT, media.next_event()).await {
                    Err(_) => return (None, "nothing".to_string()),
                    Ok(Ok(CallWireEvent::PeerLeft)) => {
                        return (Some(at.elapsed()), "peer_left".into())
                    }
                    Ok(Ok(CallWireEvent::Closed)) => return (Some(at.elapsed()), "closed".into()),
                    Ok(Err(e)) => return (Some(at.elapsed()), e.to_string()),
                    Ok(Ok(_)) => {}
                }
            }
        })
    };
    let (a_task, b_task) = (watch(a), watch(b));
    let (a_took, a_how) = a_task.await.unwrap();
    let (b_took, b_how) = b_task.await.unwrap();
    eprintln!(
        "dead QUIC member: its own leg ended after {} ({a_how}); the peer heard after {} \
         ({b_how})",
        secs(a_took),
        secs(b_took)
    );
    assert!(
        b_took.is_some_and(|d| d <= Duration::from_secs(13)),
        "the peer was told after {}",
        secs(b_took)
    );
    assert!(
        a_took.is_some_and(|d| d <= Duration::from_secs(13)),
        "the dead member's own leg ended after {}",
        secs(a_took)
    );
}

/// A member waiting alone in its room hears nothing from a peer, because there is none
/// yet — the owner of a resumed call waits there for as long as the other end's network
/// takes to come back. Its leg must not be taken for dead: the transport's own
/// keep-alives answer for it.
async fn alone_in_its_room(via: Via) {
    let relay = Relay::start().await;
    let ticket = CallTicket::mint();
    let mut a = relay.join(&ticket.call_id, via, &Path::new()).await;
    let waited = tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            match a.next_event().await {
                Ok(CallWireEvent::Joined { .. }) => {}
                other => return format!("{other:?}"),
            }
        }
    })
    .await;
    assert!(
        waited.is_err(),
        "{via:?}: a leg alone in its room ended after less than 25 s: {waited:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_alone_in_its_room_is_not_dropped_on_quic() {
    alone_in_its_room(Via::Quic).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_alone_in_its_room_is_not_dropped_on_websocket() {
    alone_in_its_room(Via::Ws).await;
}

/// A call still ringing: its caller is in the room from the moment its offers go out, and the
/// callee may answer at any moment of its 45 s ring. The shell gives that session the ring to
/// wait in (`call/ring_out.rs`: until 3 s past the ring's end, then the ordinary wait for the
/// winner) — before 0.1.70 it had the ordinary 20 s (`media::PEER_JOIN_GIVEUP`) from the room
/// join, gave up ("the peer never joined the call room") 25 s before the callee stopped
/// ringing, and a later answer met a call that was gone. A callee answering after those 20 s
/// finds the caller waiting, and the call carries voice both ways.
async fn answered_late(via: Via, after: Duration) {
    let relay = Relay::start().await;
    let ticket = CallTicket::mint();
    let mut ringing = relay.join(&ticket.call_id, via, &Path::new()).await;
    // What the shell gives a call it has just placed (`Setup::join_giveup`).
    ringing.set_join_giveup(
        Duration::from_secs(client_core::callstate::CALL_RING_TIMEOUT_SECS + 3)
            + client_core::media::PEER_JOIN_GIVEUP,
    );
    let caller = End::start(ringing, &ticket.key_b64, true, false);
    tokio::time::sleep(after).await;
    assert!(
        caller.running(),
        "{via:?}: the ringing caller gave up within {after:?}: {}",
        caller.how()
    );
    let answer = relay.join(&ticket.call_id, via, &Path::new()).await;
    let callee = End::start(answer, &ticket.key_b64, false, false);
    let deadline = Instant::now() + Duration::from_secs(15);
    while !(caller.flowing() && callee.flowing()) {
        assert!(
            Instant::now() < deadline,
            "{via:?}: voice never flowed both ways after a late answer (caller: {}, callee: {})",
            caller.how(),
            callee.how()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let before = [&caller, &callee].map(|e| e.audio.heard.load(Ordering::Relaxed));
    tokio::time::sleep(Duration::from_secs(2)).await;
    let heard = [&caller, &callee].map(|e| e.audio.heard.load(Ordering::Relaxed));
    eprintln!(
        "answered after {after:?} ({via:?}): in the next 2 s the caller heard {} frames, the \
         callee {}",
        heard[0] - before[0],
        heard[1] - before[1]
    );
    for (who, n) in ["caller", "callee"].iter().zip([0, 1]) {
        assert!(
            heard[n] - before[n] >= 80,
            "{via:?}: the {who} heard {} frames in 2 s of a late-answered call",
            heard[n] - before[n]
        );
    }
    caller.hang_up();
    callee.hang_up();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_callee_answering_after_twenty_seconds_finds_the_caller_waiting_on_quic() {
    answered_late(Via::Quic, Duration::from_secs(22)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_callee_answering_at_thirty_seconds_finds_the_caller_waiting_on_websocket() {
    answered_late(Via::Ws, Duration::from_secs(30)).await;
}

/// Both ends muted, nobody saying anything: the call goes on, and so does the voice on
/// the wire — encoded silence, every 20 ms, each way.
async fn quiet_call(via: [Via; 2], for_secs: u64) {
    let call = Call::up(via, true).await;
    let before = [&call.a, &call.b].map(|e| e.audio.heard.load(Ordering::Relaxed));
    tokio::time::sleep(Duration::from_secs(for_secs)).await;
    let after = [&call.a, &call.b].map(|e| e.audio.heard.load(Ordering::Relaxed));
    let gaps = [&call.a, &call.b].map(|e| e.audio.longest_gap_ms.load(Ordering::Relaxed));
    eprintln!(
        "quiet call ({via:?}), {for_secs} s, both muted: caller heard {} frames, callee {} \
         (of {} sent each way); longest wait between two: {} / {} ms",
        after[0] - before[0],
        after[1] - before[1],
        for_secs * 50,
        gaps[0],
        gaps[1]
    );
    assert!(
        call.a.running() && call.b.running(),
        "{via:?}: a quiet call ended: caller {}, callee {}",
        call.a.how(),
        call.b.how()
    );
    for (who, n) in ["caller", "callee"].iter().zip([0, 1]) {
        assert!(
            after[n] - before[n] >= for_secs * 50 * 9 / 10,
            "{via:?}: the {who} stopped hearing the muted peer's silence"
        );
    }
    call.hang_up();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quiet_call_is_not_a_dead_one_on_quic() {
    quiet_call([Via::Quic, Via::Quic], 30).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quiet_call_is_not_a_dead_one_on_websocket() {
    quiet_call([Via::Ws, Via::Ws], 30).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "three minutes of silence: run with --ignored quiet_for_minutes"]
async fn a_call_quiet_for_minutes_is_not_a_dead_one_quiet_for_minutes() {
    tokio::join!(
        quiet_call([Via::Quic, Via::Quic], 180),
        quiet_call([Via::Ws, Via::Ws], 180)
    );
}

/// A leg that leaves while its downlink is dead (it heard nothing, so it gave up) still
/// tells the relay, and the peer hears `peer_left` at once — not when its own watchdog
/// runs out four or five seconds of buffered voice later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_leg_that_leaves_with_its_downlink_dead_is_heard_leaving() {
    let relay = Relay::start().await;
    let ticket = CallTicket::mint();
    let (a_path, b_path) = (Path::new(), Path::new());
    let a = relay.join(&ticket.call_id, Via::Quic, &a_path).await;
    let mut b = relay.join(&ticket.call_id, Via::Quic, &b_path).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    a_path.set(DOWN_LOST);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let at = Instant::now();
    a.close().await;
    let heard = tokio::time::timeout(WAIT, async {
        loop {
            match b.next_event().await {
                Ok(CallWireEvent::PeerLeft) | Ok(CallWireEvent::Closed) | Err(_) => {
                    return at.elapsed()
                }
                Ok(_) => {}
            }
        }
    })
    .await
    .ok();
    eprintln!(
        "left with its downlink dead: the peer heard after {}",
        secs(heard)
    );
    assert!(heard.is_some_and(|d| d <= Duration::from_secs(2)));
}

/// A WebSocket leg that is first read well after it joined — the shell can spend up to
/// 15 s waiting for the audio devices before the session reads anything — with the peer's
/// frames already waiting: the frames are read, the leg is not taken for dead. (Its
/// watchdog used to run from the join, and past 10 s a coin toss between the overdue
/// timer and the waiting frames decided.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_websocket_leg_read_late_reads_what_is_waiting() {
    let relay = Relay::start().await;
    let ticket = CallTicket::mint();
    let mut a = relay.join(&ticket.call_id, Via::Ws, &Path::new()).await;
    let mut b = relay.join(&ticket.call_id, Via::Ws, &Path::new()).await;
    for _ in 0..10 {
        b.send_lossy(vec![0u8; client_core::call::WIRE_FRAME])
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_secs(12)).await;
    let mut frames = 0;
    while frames < 10 {
        match tokio::time::timeout(Duration::from_secs(2), a.next_event()).await {
            Ok(Ok(CallWireEvent::Frame(_))) => frames += 1,
            Ok(Ok(_)) => {}
            Ok(Err(e)) => panic!("a leg read late was given up with {frames} frames read: {e}"),
            Err(_) => panic!("only {frames} of 10 waiting frames arrived"),
        }
    }
}
