//! A group call of N members (3..=8) through shaped networks — the test bed for the group
//! media engine, and the voice-only baseline it will be held to ("voice unaffected").
//!
//! Every member reaches the relay through a network of its own ([`shaper`]): one uplink
//! bucket every one of its pair legs queues in (QUIC legs too: one upstream socket per
//! client address), a way back per member or per leg, and knobs that change mid-call. The
//! call is a full mesh of pair rooms ([`mesh`]); each member runs the engine its
//! [`mesh::MemberSpec`] names (`run_group_call` as [`mesh::Voice069`], or the group media
//! engine as `engine::GroupMedia`). Per pair and direction it measures voice frames sent,
//! heard and lost, click lateness p50/p90/max (`share_uplink.rs`'s clicks, one tone per
//! member so the mix can be told apart: [`voice`]), the voice tick (`share_uplink.rs`'s
//! `tick_lateness`), bytes per leg per second each way, and each uplink's queue over time
//! ([`report`]).
//!
//! ```text
//! cargo test -p client-core --test group_share                       # cross-section, debug
//! cargo test --release -p client-core --test group_share -- --ignored --nocapture grid
//! MESH_VERBOSE=1 …                                                    # events as they happen
//! ```
//!
//! Timing-sensitive runs take the machine's timing lock ([`riglock`]).
//!
//! # The voice-only baseline (`grid`, release, this machine, 2026-12-12)
//!
//! Every member on `run_group_call`, every uplink shared by all of a member's legs (unbounded
//! queue), a 20 Mb/s downlink, one-way latency 5–30 ms per member each way (pair paths
//! 10–60 ms), 30 s calls judged from 2 s after the mesh is up. Each column is the worst
//! over every pair direction (voice) or member (queue, tick) of the call; the release
//! bounds (`baseline::RELEASE`) are p90 ≤ 200, worst ≤ 250 ms, loss ≤ 2 %, leg 100–180
//! kb/s, queue p95 ≤ 20 ms, tick p99 ≤ 20 ms. Taken under the timing lock at load < 5.
//!
//! | N | via | up kb/s | click p50 | p90 | max | loss % | leg kb/s | queue p95 ms | tick p99 ms |
//! |---|-----|--------:|----:|----:|----:|-----:|----:|----:|----:|
//! | 3 | QUIC |  1500 | 123 | 123 | 123 | 0.00 | 127 | 1.7 | 1.0 |
//! | 3 | QUIC |  3000 | 102 | 102 | 102 | 0.07 | 127 | 0.8 | 1.1 |
//! | 3 | QUIC | 10000 | 103 | 103 | 103 | 0.00 | 126 | 0.0 | 1.0 |
//! | 5 | QUIC |  1500 | 122 | 122 | 122 | 0.08 | 128 | 5.1 | 1.1 |
//! | 5 | QUIC |  3000 | 122 | 122 | 122 | 0.08 | 128 | 2.5 | 1.1 |
//! | 5 | QUIC | 10000 | 108 | 108 | 108 | 0.08 | 128 | 0.0 | 1.1 |
//! | 8 | QUIC |  1500 | 124 | 124 | 125 | 0.09 | 128 | 5.1 | 1.1 |
//! | 8 | QUIC |  3000 | 128 | 129 | 129 | 0.09 | 128 | 5.1 | 1.0 |
//! | 8 | QUIC | 10000 | 126 | 126 | 126 | 0.09 | 128 | 1.5 | 1.0 |
//! | 3 | WS |  1500 | 121 | 122 | 122 | 0.00 | 115 | 0.0 | 1.1 |
//! | 3 | WS |  3000 | 102 | 122 | 122 | 0.00 | 115 | 0.0 | 1.1 |
//! | 3 | WS | 10000 | 122 | 122 | 122 | 0.00 | 115 | 0.0 | 1.0 |
//! | 5 | WS |  1500 | 122 | 122 | 122 | 0.07 | 115 | 0.0 | 1.1 |
//! | 5 | WS |  3000 | 122 | 122 | 122 | 0.07 | 115 | 1.5 | 1.1 |
//! | 5 | WS | 10000 | 124 | 124 | 124 | 0.00 | 115 | 0.0 | 1.1 |
//! | 8 | WS |  1500 | 126 | 126 | 126 | 0.16 | 115 | 6.1 | 1.1 |
//! | 8 | WS |  3000 | 170 | 171 | 171 | 0.08 | 115 | 3.8 | 1.1 |
//! | 8 | WS | 10000 | 143 | 143 | 144 | 0.08 | 115 | 1.4 | 1.1 |
//!
//! A second WebSocket run (the bound above, green): every cell within 25 ms of these; 8 at
//! 3 Mb/s 147 (was 171), 8 at 1.5 Mb/s 142 (was 126), queue p95 up to 9.2 ms.
//!
//! A pair's lateness hardly moves within a call (p50 ≈ max): it is the path, the tick's
//! phase, and `run_group_call`'s jitter queue, which keeps whatever depth it settled at
//! (≥ its 3-frame cushion) and never drains standing latency. So pairs on the same path
//! differ by a frame or two (8 on WebSocket at 3 Mb/s: m2>m5 171 ms, m5>m2 140), and after
//! a downlink that queued for seconds and recovered (`controls`, debug) that member heard
//! everyone ~130 ms later than before, for the rest of the call. An absolute "voice p90
//! ≤ 150 ms on every pair" is therefore not met by 0.1.69 itself on the longest paths; the
//! relative gate ("≤ none + 30 ms", against this table) is the one that can hold.
//!
//! Debug (the cross-section CI runs), same machine: 3 on QUIC p90 ≤ 112 ms, 5 on WS ≤ 127
//! at load < 1; at load 18–23 (other builds running) p90 up to 262 ms, ticks p99 up to
//! 400 ms — hence `baseline::DEBUG` is wide and does not judge the tick.

#[path = "group_share/baseline.rs"]
mod baseline;
#[path = "group_share/capture.rs"]
mod capture;
#[path = "group_share/collapse.rs"]
mod collapse;
#[path = "group_share/controls.rs"]
mod controls;
#[path = "group_share/engine.rs"]
mod engine;
#[path = "group_share/gates.rs"]
mod gates;
#[path = "group_share/look.rs"]
mod look;
#[path = "group_share/mesh.rs"]
mod mesh;
#[path = "group_share/opening.rs"]
mod opening;
#[path = "group_share/parity.rs"]
mod parity;
#[path = "group_share/report.rs"]
mod report;
#[path = "group_share/riglock.rs"]
mod riglock;
#[path = "group_share/shaper.rs"]
mod shaper;
#[path = "group_share/shaper_tests.rs"]
mod shaper_tests;
#[path = "group_share/share.rs"]
mod share;
#[path = "group_share/smoke.rs"]
mod smoke;
#[path = "group_share/soak.rs"]
mod soak;
#[path = "group_share/trouble.rs"]
mod trouble;
#[path = "group_share/video.rs"]
mod video;
#[path = "group_share/voice.rs"]
mod voice;
