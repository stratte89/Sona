//! The shaper measured against what it was told, with plain UDP — no engine, no relay: a
//! socket standing in for the relay counts what arrives. The engine tests' links once
//! carried 54–76 % of their rate (`internal/NOTES.md`, the share-sharpness round), and
//! every figure taken through them was wrong by that much; these are the checks that it
//! does not happen again.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;

use super::riglock;
use super::shaper::{MemberLink, PipeSpec, Shaper, Split};

/// What arrived at the far end: `(when, from, bytes)`, the first 8 bytes of each packet
/// being the sender's tag (a sequence number or a send time).
#[derive(Clone, Default)]
struct Arrivals(Arc<Mutex<Vec<Arrival>>>);

type Arrival = (Instant, SocketAddr, Vec<u8>);

impl Arrivals {
    /// Bits a second that arrived between two moments after `t0`.
    fn bps(&self, t0: Instant, from: Duration, to: Duration) -> f64 {
        let bytes: usize = self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|(at, ..)| (t0 + from..t0 + to).contains(at))
            .map(|(_, _, b)| b.len())
            .sum();
        bytes as f64 * 8.0 / (to - from).as_secs_f64()
    }
}

/// A socket standing in for the relay: records everything that arrives.
async fn far_end() -> (Arc<UdpSocket>, Arrivals) {
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let arrivals = Arrivals::default();
    let (s, a) = (sock.clone(), arrivals.clone());
    tokio::spawn(async move {
        let mut buf = vec![0u8; 2048];
        while let Ok((n, from)) = s.recv_from(&mut buf).await {
            a.0.lock()
                .unwrap()
                .push((Instant::now(), from, buf[..n].to_vec()));
        }
    });
    (sock, arrivals)
}

/// `k` client sockets, as `k` QUIC endpoints of one member.
async fn clients(k: usize) -> Vec<Arc<UdpSocket>> {
    let mut v = Vec::new();
    for _ in 0..k {
        v.push(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
    }
    v
}

/// Send `bps` of 1200-byte datagrams for `secs`, round robin over `socks`, to `to`.
async fn flood(socks: &[Arc<UdpSocket>], to: SocketAddr, bps: f64, secs: f64) {
    let start = Instant::now();
    let mut sent = 0f64;
    let pkt = vec![0x5au8; 1200];
    let mut k = 0;
    while start.elapsed().as_secs_f64() < secs {
        let due = start.elapsed().as_secs_f64() * bps / 8.0;
        while sent < due {
            let _ = socks[k % socks.len()].send_to(&pkt, to).await;
            k += 1;
            sent += pkt.len() as f64;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

fn front(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn within(got: f64, want: f64, share: f64) -> bool {
    (got - want).abs() <= want * share
}

/// Four flows of one member flooding a quarter over the uplink's rate: what gets through
/// is the rate (within 3 %), at every rate a group call meets, and the relay sees four
/// distinct flows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shared_uplink_carries_its_rate_across_flows() {
    let _rig = riglock::take("group_share shaper flood").await;
    for rate in [1_500_000u64, 3_000_000, 10_000_000, 20_000_000] {
        let (far, arrivals) = far_end().await;
        let epoch = Instant::now();
        let link = MemberLink {
            up: PipeSpec::rate(rate).queue(100),
            ..MemberLink::default()
        };
        let shaper = Shaper::new(&link, epoch);
        let port = shaper.udp(far.local_addr().unwrap()).await;
        let socks = clients(4).await;
        let t0 = Instant::now();
        flood(&socks, front(port), rate as f64 * 1.25, 3.0).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let got = arrivals.bps(t0, Duration::from_secs(1), Duration::from_secs(3));
        let sources: std::collections::HashSet<SocketAddr> = arrivals
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, f, _)| *f)
            .collect();
        let flows = shaper.flows();
        let per_flow: f64 = flows
            .iter()
            .map(|f| f.up.seconds().iter().sum::<u64>() as f64)
            .sum();
        let through: u64 = shaper.up.carried.seconds().iter().sum();
        eprintln!(
            "{:>5} kb/s: carried {:>8.0} b/s ({:+.2} %), {} flows, dropped {} kB",
            rate / 1000,
            got,
            (got / rate as f64 - 1.0) * 100.0,
            sources.len(),
            shaper.up.dropped.load(std::sync::atomic::Ordering::Relaxed) / 1000
        );
        assert!(within(got, rate as f64, 0.03), "{rate}: carried {got}");
        assert_eq!(sources.len(), 4, "one upstream socket per client address");
        assert_eq!(flows.len(), 4);
        assert_eq!(per_flow as u64, through, "every byte counted to its flow");
    }
}

/// An idle link costs a packet its own transmission and the latency; a burst queues and
/// leaves at the rate, one packet after another; a bounded queue holds what it was sized
/// for and drops the rest; and its depth reads as time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn latency_and_queueing_are_what_they_were_told() {
    let _rig = riglock::take("group_share shaper latency").await;
    // Idle: 1000 bytes at 1 Mb/s = 8 ms, plus 30 ms.
    let (far, arrivals) = far_end().await;
    let link = MemberLink {
        up: PipeSpec::rate(1_000_000).delay(30),
        ..MemberLink::default()
    };
    let shaper = Shaper::new(&link, Instant::now());
    let port = shaper.udp(far.local_addr().unwrap()).await;
    let sock = clients(1).await.remove(0);
    let mut sent = Vec::new();
    for _ in 0..10 {
        sent.push(Instant::now());
        sock.send_to(&[1u8; 1000], front(port)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let got: Vec<f64> = arrivals
        .0
        .lock()
        .unwrap()
        .iter()
        .zip(&sent)
        .map(|((at, ..), s)| (*at - *s).as_secs_f64() * 1000.0)
        .collect();
    eprintln!("idle one-way: {got:.1?} ms (38 expected)");
    assert_eq!(got.len(), 10);
    assert!(got.iter().all(|ms| (37.0..43.0).contains(ms)), "{got:?}");

    // A burst of 50 × 1000 bytes into an unbounded queue at 1 Mb/s: one every 8 ms.
    for queue in [None, Some(100u64)] {
        let (far, arrivals) = far_end().await;
        let mut up = PipeSpec::rate(1_000_000);
        up.queue_ms = queue;
        let shaper = Shaper::new(
            &MemberLink {
                up,
                ..MemberLink::default()
            },
            Instant::now(),
        );
        let port = shaper.udp(far.local_addr().unwrap()).await;
        let sock = clients(1).await.remove(0);
        let t0 = Instant::now();
        for _ in 0..50 {
            sock.send_to(&[2u8; 1000], front(port)).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        let depth = shaper.up.queue_ms();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let at: Vec<f64> = arrivals
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(a, ..)| (*a - t0).as_secs_f64() * 1000.0)
            .collect();
        eprintln!(
            "burst, queue {queue:?}: {} through, depth at 20 ms {depth:.0} ms, last at {:.1} ms",
            at.len(),
            at.last().copied().unwrap_or(0.0)
        );
        match queue {
            None => {
                assert_eq!(at.len(), 50);
                for (k, ms) in at.iter().enumerate() {
                    let due = (k + 1) as f64 * 8.0;
                    assert!(
                        (ms - due).abs() < 4.0,
                        "packet {k} at {ms:.1} ms, due {due}"
                    );
                }
                // 400 ms queued, 20 ms of it gone.
                assert!((370.0..=390.0).contains(&depth), "depth {depth}");
            }
            Some(limit) => {
                // What fits in 100 ms at 1 Mb/s, the packet in service and one over the
                // edge (the limit is checked before a packet is added).
                assert!((12..=15).contains(&at.len()), "{} through", at.len());
                assert!(depth <= limit as f64, "depth {depth}");
                assert!(shaper.up.dropped.load(std::sync::atomic::Ordering::Relaxed) > 30_000);
            }
        }
    }
}

/// Flows are served in the order their packets were handed over, whichever flow they
/// belong to; and the way back is shared or not as told: one flow flooding its path
/// delays another's only when they share the member's downlink.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flows_queue_in_hand_over_order_and_ways_back_split_as_told() {
    let _rig = riglock::take("group_share shaper flows").await;
    let (far, arrivals) = far_end().await;
    let shaper = Shaper::new(
        &MemberLink {
            up: PipeSpec::rate(2_000_000),
            ..MemberLink::default()
        },
        Instant::now(),
    );
    let port = shaper.udp(far.local_addr().unwrap()).await;
    let socks = clients(3).await;
    for seq in 0u64..60 {
        let mut pkt = seq.to_be_bytes().to_vec();
        pkt.resize(500, 0);
        socks[(seq % 3) as usize]
            .send_to(&pkt, front(port))
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let order: Vec<u64> = arrivals
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, b)| u64::from_be_bytes(b[..8].try_into().unwrap()))
        .collect();
    assert_eq!(order, (0..60).collect::<Vec<_>>(), "FIFO across flows");

    for split in [Split::PerFlow, Split::PerMember] {
        let (far, arrivals) = far_end().await;
        let epoch = Instant::now();
        let shaper = Shaper::new(
            &MemberLink {
                down: PipeSpec::rate(500_000),
                split,
                ..MemberLink::default()
            },
            epoch,
        );
        let port = shaper.udp(far.local_addr().unwrap()).await;
        let ab = clients(2).await;
        // Each flow says hello, so the far end learns its address.
        for (i, s) in ab.iter().enumerate() {
            s.send_to(&[i as u8; 8], front(port)).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let addrs: Vec<SocketAddr> = {
            let a = arrivals.0.lock().unwrap();
            (0..2)
                .map(|i| a.iter().find(|(_, _, b)| b[0] == i as u8).unwrap().1)
                .collect()
        };
        // Flow B listens for probes stamped with their send time.
        let b = ab[1].clone();
        let lat: Arc<Mutex<Vec<f64>>> = Arc::default();
        let l = lat.clone();
        let listener = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok(n) = b.recv(&mut buf).await {
                if n == 100 {
                    let us = u64::from_be_bytes(buf[..8].try_into().unwrap());
                    let now = epoch.elapsed().as_micros() as u64;
                    l.lock().unwrap().push((now - us) as f64 / 1000.0);
                }
            }
        });
        // Flow A's path flooded at twice the downlink for a second; B probed meanwhile.
        let (fa, fb) = (far.clone(), addrs[1]);
        let flooder = tokio::spawn(async move {
            let t0 = Instant::now();
            let mut sent = 0f64;
            while t0.elapsed() < Duration::from_secs(1) {
                while sent < t0.elapsed().as_secs_f64() * 1_000_000.0 / 8.0 {
                    let _ = fa.send_to(&[9u8; 1000], addrs[0]).await;
                    sent += 1000.0;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        for _ in 0..20 {
            let mut probe = (epoch.elapsed().as_micros() as u64).to_be_bytes().to_vec();
            probe.resize(100, 0);
            far.send_to(&probe, fb).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        flooder.await.unwrap();
        // The shared downlink's backlog drains (half a second or so) before the last probe.
        let drained = Instant::now() + Duration::from_secs(3);
        while lat.lock().unwrap().len() < 20 && Instant::now() < drained {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        listener.abort();
        let mut l = lat.lock().unwrap().clone();
        l.sort_by(|x, y| x.partial_cmp(y).unwrap());
        let p90 = l[(l.len() - 1) * 9 / 10];
        eprintln!("{split:?}: B's probes {} heard, p90 {p90:.1} ms", l.len());
        assert_eq!(l.len(), 20, "every probe arrives (unbounded queue)");
        match split {
            Split::PerFlow => assert!(p90 < 15.0, "B queued behind A on a path of its own"),
            Split::PerMember => assert!(p90 > 150.0, "B did not queue behind A on one downlink"),
        }
    }
}

/// The rate changes the moment it is changed, mid-flood; a dead network drops and a
/// stalled one holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rates_change_at_runtime() {
    let _rig = riglock::take("group_share shaper runtime").await;
    let (far, arrivals) = far_end().await;
    let link = MemberLink {
        up: PipeSpec::rate(4_000_000).queue(50),
        ..MemberLink::default()
    };
    let shaper = Shaper::new(&link, Instant::now());
    let port = shaper.udp(far.local_addr().unwrap()).await;
    let socks = clients(2).await;
    let t0 = Instant::now();
    let s2 = shaper.clone();
    let switcher = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        s2.set_up(Some(1_000_000));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        s2.up.outage(true);
        tokio::time::sleep(Duration::from_millis(500)).await;
        s2.set_up(Some(1_000_000));
    });
    flood(&socks, front(port), 5_000_000.0, 3.8).await;
    switcher.await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let s = Duration::from_millis;
    let before = arrivals.bps(t0, s(500), s(1500));
    let after = arrivals.bps(t0, s(2000), s(3000));
    let dead = arrivals.bps(t0, s(3100), s(3450));
    let back = arrivals.bps(t0, s(3550), s(3800));
    eprintln!("4M {before:.0}, then 1M {after:.0}, dead {dead:.0}, back {back:.0} b/s");
    assert!(within(before, 4e6, 0.04), "{before}");
    assert!(within(after, 1e6, 0.04), "{after}");
    assert_eq!(dead, 0.0, "a dead network carries nothing");
    assert!(within(back, 1e6, 0.15), "{back}");
}
