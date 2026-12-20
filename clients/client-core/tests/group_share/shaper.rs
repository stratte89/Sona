//! One member's network: a shaped uplink every one of its connections shares, and a way
//! back that is shaped per member or per connection.
//!
//! `share_uplink.rs` has the same link for one leg (`Pipe`, `shaped_tcp`, `shaped_udp`).
//! Its UDP forwarder remembers one client address, and every QUIC leg of a group call is
//! a quinn endpoint of its own — so N legs of one member could not share one shaped
//! uplink there. Here every client address gets an upstream socket of its own (the relay
//! sees N distinct flows, as from behind a NAT), and all of them queue, in the order they
//! were handed over, in the member's one uplink bucket.
//!
//! The queueing is `share_uplink.rs`'s `Pipe`, unchanged in substance (and measured the
//! same way: see `shaper_tests.rs`): a leaky bucket with no burst credit, a packet put into
//! it when it arrived (or when the bucket is next free) and through when its own bits have
//! been sent, never at whenever the task woke (the test links once carried 54–76 % of their
//! rate for that reason: `internal/NOTES.md`, the share-sharpness round). What is new:
//! every knob can be changed while a call runs ([`Bucket::set`]), the bucket's depth can be
//! read at any moment ([`Bucket::queue_ms`]), bytes are counted per flow and second, and
//! an outage can drop instead of hold ([`Bucket::outage`]).

// Harness surface for the group media engine's tests: not every test uses every part of it.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

/// One direction's knobs. `Default` is an unshaped, lossless, immediate direction.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PipeSpec {
    /// Bits a second; `None` unshaped, `Some(0)` an outage (everything waits).
    pub bps: Option<u64>,
    /// One-way latency added after the bucket.
    pub delay_ms: u64,
    /// Extra latency wandering between 0 and this, re-drawn ten times a second; order is
    /// kept (a queue somewhere breathing, not packets overtaking).
    pub jitter_ms: u64,
    /// Share of datagrams lost outright (UDP only: a TCP forwarder cannot lose a byte).
    pub loss: f64,
    /// Deepest the queue may get, as time at the current rate; `None` unbounded (the
    /// hostile case, a bufferbloated home link). Past it UDP is tail-dropped and TCP is
    /// not read.
    pub queue_ms: Option<u64>,
}

impl PipeSpec {
    pub fn rate(bps: u64) -> PipeSpec {
        PipeSpec {
            bps: Some(bps),
            ..PipeSpec::default()
        }
    }
    pub fn delay(mut self, ms: u64) -> PipeSpec {
        self.delay_ms = ms;
        self
    }
    pub fn jitter(mut self, ms: u64) -> PipeSpec {
        self.jitter_ms = ms;
        self
    }
    pub fn loss(mut self, share: f64) -> PipeSpec {
        self.loss = share;
        self
    }
    pub fn queue(mut self, ms: u64) -> PipeSpec {
        self.queue_ms = Some(ms);
        self
    }
}

/// How a member's way back is shaped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Split {
    /// One bucket for everything coming back to the member: its downlink.
    #[default]
    PerMember,
    /// A bucket of its own for each connection: each pair's path, separately.
    PerFlow,
}

/// A member's network: the uplink, the way back, and how the way back is split.
#[derive(Clone, Debug, Default)]
pub struct MemberLink {
    pub up: PipeSpec,
    pub down: PipeSpec,
    pub split: Split,
}

/// Bytes counted into whole seconds of the run.
#[derive(Default)]
pub struct PerSecond(Mutex<Vec<u64>>);

impl PerSecond {
    fn add(&self, second: usize, bytes: usize) {
        let mut v = self.0.lock().unwrap();
        if v.len() <= second {
            v.resize(second + 1, 0);
        }
        v[second] += bytes as u64;
    }

    /// Every second so far.
    pub fn seconds(&self) -> Vec<u64> {
        self.0.lock().unwrap().clone()
    }

    /// Bits a second between two moments of the run (whole seconds, `from` included).
    pub fn bps(&self, from_ms: u32, to_ms: u32) -> f64 {
        let (from, to) = (from_ms as usize / 1000, to_ms as usize / 1000);
        let v = self.0.lock().unwrap();
        let bytes: u64 = v.iter().skip(from).take(to.saturating_sub(from)).sum();
        bytes as f64 * 8.0 / to.saturating_sub(from).max(1) as f64
    }
}

/// Hands a packet on (to a socket, to a connection's writer). Called in release order.
type Deliver = Box<dyn FnOnce(Vec<u8>) + Send>;

struct Item {
    bytes: Vec<u8>,
    deliver: Deliver,
    arrived: Instant,
    /// The flow's own count for this direction.
    count: Option<Arc<PerSecond>>,
}

fn xorshift(mut x: u32) -> u32 {
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    x
}

/// One direction of a link, shared by whatever is pushed into it (FIFO in hand-over order).
pub struct Bucket {
    tx: UnboundedSender<Item>,
    spec: Mutex<PipeSpec>,
    /// An outage drops datagrams (a dead network) rather than holding them (a stall).
    dead: AtomicBool,
    queued: AtomicUsize,
    epoch: Instant,
    dice: Mutex<u32>,
    /// Bytes through the bucket, by the second they were through.
    pub carried: PerSecond,
    /// Bytes thrown away: tail drops, losses, a dead network.
    pub dropped: AtomicU64,
}

impl Bucket {
    pub fn new(spec: PipeSpec, epoch: Instant) -> Arc<Bucket> {
        let (tx, mut rx) = unbounded_channel::<Item>();
        let (rel_tx, mut rel_rx) = unbounded_channel::<(Vec<u8>, Deliver, Instant)>();
        let bucket = Arc::new(Bucket {
            tx,
            spec: Mutex::new(spec),
            dead: AtomicBool::new(false),
            queued: AtomicUsize::new(0),
            epoch,
            dice: Mutex::new(0x2545_f491),
            carried: PerSecond::default(),
            dropped: AtomicU64::new(0),
        });
        // Release in order, at each packet's moment: one task, so nothing overtakes.
        tokio::spawn(async move {
            while let Some((bytes, deliver, at)) = rel_rx.recv().await {
                tokio::time::sleep_until(at.into()).await;
                deliver(bytes);
            }
        });
        let weak = Arc::downgrade(&bucket);
        tokio::spawn(async move {
            let mut next_free = Instant::now();
            let mut rng = 0x9e37_79b9u32;
            let mut wander = (0u64, Instant::now());
            // Latency never lets a later packet out before an earlier one.
            let mut last_release = Instant::now();
            while let Some(item) = rx.recv().await {
                let Some(b) = weak.upgrade() else { return };
                // Into the bucket when it arrived, or when the bucket is next free if that
                // is later; through when its own bits are sent (see the module doc).
                let mut taken = item.arrived;
                let mut through = None;
                loop {
                    let bps = b.spec.lock().unwrap().bps;
                    match bps {
                        None => break,
                        Some(0) => {
                            // An outage: nothing is banked for after it.
                            tokio::time::sleep(Duration::from_millis(5)).await;
                            taken = Instant::now();
                            next_free = next_free.max(taken);
                        }
                        Some(bps) => {
                            let start = next_free.max(taken);
                            let now = Instant::now();
                            if start > now {
                                tokio::time::sleep(start - now).await;
                                continue; // the rate may have changed while this waited
                            }
                            let cost =
                                Duration::from_secs_f64(item.bytes.len() as f64 * 8.0 / bps as f64);
                            next_free = start + cost;
                            through = Some(next_free);
                            break;
                        }
                    }
                }
                let through = through.unwrap_or_else(Instant::now);
                b.queued.fetch_sub(item.bytes.len(), Ordering::Relaxed);
                let second = through.saturating_duration_since(b.epoch).as_secs() as usize;
                b.carried.add(second, item.bytes.len());
                if let Some(count) = &item.count {
                    count.add(second, item.bytes.len());
                }
                let (delay_ms, jitter_ms) = {
                    let s = b.spec.lock().unwrap();
                    (s.delay_ms, s.jitter_ms)
                };
                if jitter_ms > 0 && wander.1.elapsed() >= Duration::from_millis(100) {
                    rng = xorshift(rng);
                    wander = (rng as u64 % (jitter_ms + 1), Instant::now());
                } else if jitter_ms == 0 {
                    wander.0 = 0;
                }
                let at = (through + Duration::from_millis(delay_ms + wander.0)).max(last_release);
                last_release = at;
                if rel_tx.send((item.bytes, item.deliver, at)).is_err() {
                    return;
                }
            }
        });
        bucket
    }

    /// The knobs as they are now.
    pub fn spec(&self) -> PipeSpec {
        self.spec.lock().unwrap().clone()
    }

    /// Change the knobs mid-run. A packet already through keeps its latency; one waiting
    /// for the bucket goes at the new rate.
    pub fn set(&self, spec: PipeSpec) {
        *self.spec.lock().unwrap() = spec;
        self.dead.store(false, Ordering::Relaxed);
    }

    pub fn set_rate(&self, bps: Option<u64>) {
        self.spec.lock().unwrap().bps = bps;
        self.dead.store(false, Ordering::Relaxed);
    }

    /// An outage: `dead` drops datagrams and refuses new connections (a network gone
    /// silent); otherwise everything waits (a stall). Ended by [`Bucket::set_rate`].
    pub fn outage(&self, dead: bool) {
        self.spec.lock().unwrap().bps = Some(0);
        self.dead.store(dead, Ordering::Relaxed);
    }

    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed)
    }

    /// Bytes waiting for the bucket (the one in service included).
    pub fn queued_bytes(&self) -> usize {
        self.queued.load(Ordering::Relaxed)
    }

    /// How long the queue is, in ms at the current rate: 0 unshaped; during an outage
    /// `f64::INFINITY` while anything waits.
    pub fn queue_ms(&self) -> f64 {
        let q = self.queued_bytes();
        match self.spec.lock().unwrap().bps {
            None => 0.0,
            Some(0) if q > 0 => f64::INFINITY,
            Some(0) => 0.0,
            Some(bps) => q as f64 * 8000.0 / bps as f64,
        }
    }

    /// No room for more: a TCP forwarder waits, a UDP one drops.
    pub fn full(&self) -> bool {
        let spec = self.spec.lock().unwrap();
        let (Some(ms), Some(bps)) = (spec.queue_ms, spec.bps) else {
            return false;
        };
        bps > 0 && self.queued_bytes() as u64 * 8000 > bps * ms
    }

    fn lose(&self) -> bool {
        let loss = self.spec.lock().unwrap().loss;
        if loss <= 0.0 {
            return false;
        }
        let mut dice = self.dice.lock().unwrap();
        *dice = xorshift(*dice);
        (*dice as f64 / u32::MAX as f64) < loss
    }

    /// Hand a datagram over: dropped if the network is dead, the dice say so or the queue
    /// is full; otherwise queued behind everything handed over before it.
    fn push_datagram(&self, bytes: Vec<u8>, count: Option<Arc<PerSecond>>, deliver: Deliver) {
        if self.is_dead() || self.lose() || self.full() {
            self.dropped
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            return;
        }
        self.push(bytes, count, deliver);
    }

    /// Hand bytes over unconditionally (a TCP stream; the caller has waited for room).
    fn push(&self, bytes: Vec<u8>, count: Option<Arc<PerSecond>>, deliver: Deliver) {
        self.queued.fetch_add(bytes.len(), Ordering::Relaxed);
        let _ = self.tx.send(Item {
            bytes,
            deliver,
            arrived: Instant::now(),
            count,
        });
    }
}

/// What carried one connection: a QUIC endpoint's datagrams, or one TCP connection.
pub struct Flow {
    pub id: usize,
    pub udp: bool,
    /// The client's own address (QUIC) or port (TCP).
    pub client: SocketAddr,
    /// What the harness says this flow is ("m0>m2": m0's leg to m2).
    pub label: Mutex<String>,
    /// Bytes this flow put through the uplink, and got through the way back, per second.
    pub up: Arc<PerSecond>,
    pub down: Arc<PerSecond>,
    /// The way back, if it is this flow's own ([`Split::PerFlow`]).
    pub own_down: Option<Arc<Bucket>>,
}

impl Flow {
    pub fn label(&self) -> String {
        self.label.lock().unwrap().clone()
    }
}

/// One member's network, with a front door for each transport.
pub struct Shaper {
    pub up: Arc<Bucket>,
    /// The member's downlink ([`Split::PerMember`]); unused per flow.
    pub down: Arc<Bucket>,
    down_spec: Mutex<PipeSpec>,
    split: Split,
    flows: Mutex<Vec<Arc<Flow>>>,
    next_id: AtomicUsize,
    epoch: Instant,
}

impl Shaper {
    pub fn new(link: &MemberLink, epoch: Instant) -> Arc<Shaper> {
        Arc::new(Shaper {
            up: Bucket::new(link.up.clone(), epoch),
            down: Bucket::new(link.down.clone(), epoch),
            down_spec: Mutex::new(link.down.clone()),
            split: link.split,
            flows: Mutex::default(),
            next_id: AtomicUsize::new(0),
            epoch,
        })
    }

    fn new_flow(&self, udp: bool, client: SocketAddr) -> Arc<Flow> {
        let own_down = (self.split == Split::PerFlow)
            .then(|| Bucket::new(self.down_spec.lock().unwrap().clone(), self.epoch));
        let flow = Arc::new(Flow {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            udp,
            client,
            label: Mutex::new(String::new()),
            up: Arc::default(),
            down: Arc::default(),
            own_down,
        });
        self.flows.lock().unwrap().push(flow.clone());
        flow
    }

    /// Every flow so far, oldest first.
    pub fn flows(&self) -> Vec<Arc<Flow>> {
        self.flows.lock().unwrap().clone()
    }

    /// The way back for a flow.
    fn down_of(&self, flow: &Flow) -> Arc<Bucket> {
        flow.own_down.clone().unwrap_or_else(|| self.down.clone())
    }

    /// Change the uplink's rate (`None` unshaped, `Some(0)` a stall).
    pub fn set_up(&self, bps: Option<u64>) {
        self.up.set_rate(bps);
    }

    /// Change the way back's rate: the member's downlink, or every flow's path and the
    /// one flows opened later get.
    pub fn set_down(&self, bps: Option<u64>) {
        self.down_spec.lock().unwrap().bps = bps;
        self.down.set_rate(bps);
        for flow in self.flows() {
            if let Some(b) = &flow.own_down {
                b.set_rate(bps);
            }
        }
    }

    /// Replace the way back's knobs wholesale (every flow's too, per flow).
    pub fn set_down_spec(&self, spec: PipeSpec) {
        *self.down_spec.lock().unwrap() = spec.clone();
        self.down.set(spec.clone());
        for flow in self.flows() {
            if let Some(b) = &flow.own_down {
                b.set(spec.clone());
            }
        }
    }

    /// The member's network goes away (`dead`) or stalls, both ways.
    pub fn outage(&self, dead: bool) {
        self.up.outage(dead);
        self.down.outage(dead);
        for flow in self.flows() {
            if let Some(b) = &flow.own_down {
                b.outage(dead);
            }
        }
    }

    /// A UDP front door to `upstream`: one upstream socket per client address, every
    /// client's datagrams into the one uplink. Returns the port to send to.
    pub async fn udp(self: &Arc<Self>, upstream: SocketAddr) -> u16 {
        let front = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let port = front.local_addr().unwrap().port();
        let me = self.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let mut backs: std::collections::HashMap<
                SocketAddr,
                (Arc<Flow>, Arc<tokio::net::UdpSocket>),
            > = std::collections::HashMap::new();
            while let Ok((n, from)) = front.recv_from(&mut buf).await {
                let (flow, back) = match backs.get(&from) {
                    Some(fb) => fb.clone(),
                    None => {
                        let Some(back) = connected_udp(upstream) else {
                            continue;
                        };
                        let flow = me.new_flow(true, from);
                        spawn_way_back(me.clone(), flow.clone(), back.clone(), front.clone());
                        backs.insert(from, (flow.clone(), back.clone()));
                        (flow, back)
                    }
                };
                me.up.push_datagram(
                    buf[..n].to_vec(),
                    Some(flow.up.clone()),
                    Box::new(move |bytes| {
                        let _ = back.try_send(&bytes);
                    }),
                );
            }
        });
        port
    }

    /// A TCP front door to `upstream`: every connection's bytes into the one uplink, each
    /// one's way back through the member's downlink or a bucket of its own.
    ///
    /// The member's connections are accepted with a receive buffer of [`tcp_window`]: what a
    /// connection has sent and this end not yet taken into the uplink is then a few
    /// packets, as on a real path, where everything past a router's queue is dropped and
    /// the sender keeps it. With the kernel's default (128 kB to start, about 90 kB of it
    /// taken from a sender this never reads, and growing while it is read quickly) each
    /// connection carried a hidden buffer of its own beside the uplink's queue — seconds of
    /// a 700 kbit/s uplink shared by four legs, in front of each leg's voice, where a real
    /// network holds none.
    pub async fn tcp(self: &Arc<Self>, upstream: SocketAddr) -> SocketAddr {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        if let Some(window) = tcp_window() {
            socket.set_recv_buffer_size(window).unwrap();
        }
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1024).unwrap();
        let addr = listener.local_addr().unwrap();
        let me = self.clone();
        tokio::spawn(async move {
            while let Ok((client, from)) = listener.accept().await {
                // A connection opened into a dead network never reaches the far end.
                if me.up.is_dead() {
                    drop(client);
                    continue;
                }
                let me = me.clone();
                tokio::spawn(async move {
                    let Ok(server) = tokio::net::TcpStream::connect(upstream).await else {
                        return;
                    };
                    let _ = client.set_nodelay(true);
                    let _ = server.set_nodelay(true);
                    let flow = me.new_flow(false, from);
                    let (cr, cw) = client.into_split();
                    let (sr, sw) = server.into_split();
                    let up = tokio::spawn(carry(cr, sw, me.up.clone(), flow.up.clone()));
                    let down = tokio::spawn(carry(sr, cw, me.down_of(&flow), flow.down.clone()));
                    let (stop_up, stop_down) = (up.abort_handle(), down.abort_handle());
                    tokio::select! {
                        _ = up => {}
                        _ = down => {}
                    }
                    stop_up.abort();
                    stop_down.abort();
                });
            }
        });
        addr
    }
}

/// The receive buffer a member's TCP connections are accepted with (see [`Shaper::tcp`]):
/// 4 kB (the kernel doubles it), or `SHAPER_TCP_WINDOW` bytes — `0` for the kernel's
/// default, as before 0.1.71.
pub fn tcp_window() -> Option<u32> {
    match std::env::var("SHAPER_TCP_WINDOW")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
    {
        Some(0) => None,
        Some(bytes) => Some(bytes),
        None => Some(4096),
    }
}

/// A UDP socket of our own, connected to `upstream`.
fn connected_udp(upstream: SocketAddr) -> Option<Arc<tokio::net::UdpSocket>> {
    let s = std::net::UdpSocket::bind("127.0.0.1:0").ok()?;
    s.connect(upstream).ok()?;
    s.set_nonblocking(true).ok()?;
    Some(Arc::new(tokio::net::UdpSocket::from_std(s).ok()?))
}

/// Datagrams from upstream to one client, through its way back.
fn spawn_way_back(
    shaper: Arc<Shaper>,
    flow: Arc<Flow>,
    back: Arc<tokio::net::UdpSocket>,
    front: Arc<tokio::net::UdpSocket>,
) {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 2048];
        let to = flow.client;
        let down = shaper.down_of(&flow);
        while let Ok(n) = back.recv(&mut buf).await {
            let front = front.clone();
            down.push_datagram(
                buf[..n].to_vec(),
                Some(flow.down.clone()),
                Box::new(move |bytes| {
                    let _ = front.try_send_to(&bytes, to);
                }),
            );
        }
    });
}

/// Copy one direction of a TCP connection through a bucket, in order.
async fn carry(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    bucket: Arc<Bucket>,
    count: Arc<PerSecond>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (out_tx, mut out_rx) = unbounded_channel::<Vec<u8>>();
    let writer = tokio::spawn(async move {
        while let Some(bytes) = out_rx.recv().await {
            if to.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    // Packet-sized reads: the bucket then releases the stream the way a link would.
    let mut buf = vec![0u8; 1200];
    loop {
        while bucket.full() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let out = out_tx.clone();
                bucket.push(
                    buf[..n].to_vec(),
                    Some(count.clone()),
                    Box::new(move |bytes| {
                        let _ = out.send(bytes);
                    }),
                );
            }
        }
    }
    // Let what is queued leave before the write side goes.
    drop(out_tx);
    let _ = writer.await;
}
