//! A bad link is not a dead one.
//!
//! The other side of `call_liveness`: a session ends when it has heard nothing from its
//! peer for `media::PEER_SILENCE_DROP`, and nothing short of a path that has stopped
//! carrying anything may get there. Datagram loss of five and ten per cent, the link
//! stalling for 300 ms every two seconds, and a single stall of five seconds (a Wi-Fi
//! roam, a train between two cells) must all leave the call up — and say how long the
//! longest wait for the peer's voice actually was, which is the margin the threshold has.
//!
//! Its own binary because loss like this may demote QUIC for the rest of the process
//! (`quicmedia::demote_quic_media`); see the harness.

use std::sync::atomic::Ordering;
use std::time::Duration;

mod common;
#[path = "liveness/harness.rs"]
mod harness;
use harness::*;

/// `for_secs` of a flowing call while `stall_every` holds each path for `stall` at a time
/// (the two paths out of step); both ends must still be in the call.
async fn bad_link(via: [Via; 2], loss: [f64; 2], stall: Duration, stall_every: Duration) {
    let call = Call::up(via, false).await;
    call.a_path.loss(loss[0]);
    call.b_path.loss(loss[1]);
    let stalls = {
        let (a, b) = (call.a_path.clone(), call.b_path.clone());
        tokio::spawn(async move {
            loop {
                a.stall(stall);
                tokio::time::sleep(stall_every / 2).await;
                b.stall(stall);
                tokio::time::sleep(stall_every / 2).await;
            }
        })
    };
    let for_secs = 40;
    let before = [&call.a, &call.b].map(|e| e.audio.heard.load(Ordering::Relaxed));
    tokio::time::sleep(Duration::from_secs(for_secs)).await;
    stalls.abort();
    let after = [&call.a, &call.b].map(|e| e.audio.heard.load(Ordering::Relaxed));
    let gaps = [&call.a, &call.b].map(|e| e.audio.longest_gap_ms.load(Ordering::Relaxed));
    eprintln!(
        "bad link ({via:?}, loss {loss:?}, {stall:?} stalls every {stall_every:?}), {for_secs} \
         s: caller heard {} frames, callee {} (of {} each way); longest wait between two: \
         {} / {} ms",
        after[0] - before[0],
        after[1] - before[1],
        for_secs * 50,
        gaps[0],
        gaps[1]
    );
    assert!(
        call.a.running() && call.b.running(),
        "{via:?}: a bad but live link was taken for a dead one: caller {}, callee {}",
        call.a.how(),
        call.b.how()
    );
    call.hang_up();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lossy_stalling_link_is_not_a_dead_one_on_quic() {
    bad_link(
        [Via::Quic, Via::Quic],
        [0.10, 0.05],
        Duration::from_millis(300),
        Duration::from_secs(2),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalling_link_is_not_a_dead_one_on_websocket() {
    // (TCP loses nothing here; what loss does to it is delay, which the stalls are.)
    bad_link(
        [Via::Ws, Via::Ws],
        [0.0, 0.0],
        Duration::from_millis(300),
        Duration::from_secs(2),
    )
    .await;
}

/// One long stall, both ways, on one end's path: everything held for five seconds, then
/// delivered.
async fn one_long_stall(via: [Via; 2]) {
    let call = Call::up(via, false).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    call.a_path.stall(Duration::from_secs(5));
    tokio::time::sleep(Duration::from_secs(15)).await;
    let gaps = [&call.a, &call.b].map(|e| e.audio.longest_gap_ms.load(Ordering::Relaxed));
    eprintln!(
        "one 5 s stall ({via:?}): longest wait for the peer's voice {} / {} ms",
        gaps[0], gaps[1]
    );
    assert!(
        call.a.running() && call.b.running(),
        "{via:?}: a 5 s stall ended the call: caller {}, callee {}",
        call.a.how(),
        call.b.how()
    );
    call.hang_up();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_five_second_stall_is_ridden_out_on_quic() {
    one_long_stall([Via::Quic, Via::Quic]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_five_second_stall_is_ridden_out_on_websocket() {
    one_long_stall([Via::Ws, Via::Ws]).await;
}
