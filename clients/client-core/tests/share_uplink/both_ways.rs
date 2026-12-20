//! Both ends of a call sharing a screen at once.
//!
//! Until this release only one end of a call could share. Now both may, and neither share
//! may be worse for the other's being on — frames a second, picture size, rung, how late
//! the voice is — beyond what a link has to give up for carrying both. So each direction
//! is measured against the same links with only that end sharing.
//!
//! What couples the two directions: each end's uplink now carries its own share *and* the
//! reports that steer the other end's (`uplink::Report`, every 100 ms); its downlink the
//! other's share *and* the reports that steer its own. And on each machine, its own encode
//! now competes with the decode of the other's. Each end runs on a runtime of its own, as
//! two machines would ([`Scenario::machines`]).
//!
//! ```text
//! cargo test --release --test share_uplink -- --ignored --nocapture --test-threads=1 two_way_table
//! BOTH=asym BOTH_VIA=ws BOTH_CONTENT=still cargo test --release --test share_uplink -- --ignored --nocapture two_way_table
//! ```

use super::*;

/// A link of `up` bits a second to the relay and `down` from it, 10 ms each way.
fn link(up: u64, down: u64) -> LinkSpec {
    LinkSpec {
        up: vec![(0, up)],
        down: vec![(0, down)],
        ..LinkSpec::default()
    }
    .delay(10)
}

/// What stands between each end and the relay.
struct Pair {
    name: &'static str,
    /// The end that shares first ("A"); `None`, straight to the relay.
    a: Option<LinkSpec>,
    /// The other ("B").
    b: Option<LinkSpec>,
}

fn pairs() -> Vec<Pair> {
    const ROOMY: u64 = 10_000_000;
    vec![
        // No link at all: what the machine does to a call, and nothing else.
        Pair {
            name: "open",
            a: None,
            b: None,
        },
        Pair {
            name: "10m",
            a: Some(link(ROOMY, ROOMY)),
            b: Some(link(ROOMY, ROOMY)),
        },
        Pair {
            name: "3m",
            a: Some(link(3_000_000, 3_000_000)),
            b: Some(link(3_000_000, 3_000_000)),
        },
        // A home line at A, 6 down and 1.5 up: A's share has 1.5 Mbit/s, and B's has A's
        // 6 — which also carries the reports that steer A's.
        Pair {
            name: "asym",
            a: Some(link(1_500_000, 6_000_000)),
            b: Some(link(ROOMY, ROOMY)),
        },
        // A's whole connection is small: each share, and the reports steering each, through
        // 800 kbit/s one way or the other.
        Pair {
            name: "800k",
            a: Some(link(800_000, 800_000)),
            b: Some(link(ROOMY, ROOMY)),
        },
    ]
    .into_iter()
    .chain(physics())
    .chain(custom())
    .collect()
}

/// `BOTH_LINK=<up>,<down>` (bits a second): a pair named "custom" with that link at A and
/// B straight to the relay — to put a share at a rung of one's choosing.
fn custom() -> Option<Pair> {
    let spec = std::env::var("BOTH_LINK").ok()?;
    let (up, down) = spec.split_once(',')?;
    Some(Pair {
        name: "custom",
        a: Some(link(up.parse().ok()?, down.parse().ok()?)),
        b: None,
    })
}

/// The controls for the two pairs where a share has the other's traffic on its own
/// uplink: A's link with as much less up as B's share puts on it — its reports, and the
/// transport's acknowledgements of it: what A's uplink carries with only B sharing
/// (`two_way_table`'s "watching" lines: 187 and 159 kbit/s on QUIC) less A's voice (about
/// 124: 112 sealed, and the transport's framing) — 63 kbit/s for "asym", 35 for "800k",
/// unless `BOTH_LESS` says. Shared one way, what A gets here is what the physics of the
/// link leaves it in `Both`. Only by name: `BOTH=physics`.
fn physics() -> Vec<Pair> {
    if !std::env::var("BOTH").is_ok_and(|only| only.starts_with("physics")) {
        return Vec::new();
    }
    let less = |up: u64, measured: u64| -> u64 {
        up - std::env::var("BOTH_LESS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(measured)
    };
    vec![
        Pair {
            name: "physics-asym",
            a: Some(link(less(1_500_000, 63_000), 6_000_000)),
            b: Some(link(10_000_000, 10_000_000)),
        },
        Pair {
            name: "physics-800k",
            a: Some(link(less(800_000, 35_000), 800_000)),
            b: Some(link(10_000_000, 10_000_000)),
        },
    ]
}

/// What is on each end's screen, and its size.
type Picture = (Content, (usize, usize));

/// When each end starts sharing, ms into the call, if it does.
const A_AT: u64 = 1_000;
const B_AT: u64 = 2_000;

/// Who shares in a run.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Who {
    A,
    B,
    Both,
    /// The control: A alone and B alone, as two calls at once, each through its own relay
    /// and its own pair of links. Two-way sharing's load on this machine — two encodes, two
    /// decodes, twice the links to shape — without any of its coupling on the wire. A share
    /// worse in `Both` than here is worse for the other share being on the same links; one
    /// worse here than alone is worse for the machine running both ends of the call.
    Parallel,
    /// Nobody shares: a voice call, through the same links — what the voice tick is
    /// without any video on the machine.
    Nobody,
}

impl Who {
    fn shares(self) -> [bool; 2] {
        match self {
            Who::Nobody => [false, false],
            _ => [self != Who::B, self != Who::A],
        }
    }

    fn label(self) -> &'static str {
        match self {
            Who::A | Who::B => "alone",
            Who::Both => "both",
            Who::Parallel => "2call",
            Who::Nobody => "none",
        }
    }
}

fn scenario(pair: &Pair, via: Via, (content, size): Picture, who: Who, secs: u64) -> Scenario {
    let [a, b] = who.shares();
    Scenario {
        sharer_via: via,
        watcher_via: via,
        watcher_link: pair.b.clone(),
        size,
        content,
        share_at_ms: if a { A_AT } else { NEVER },
        watcher_shares_at_ms: b.then_some(B_AT),
        machines: true,
        verbose: std::env::var("BOTH_VERBOSE").is_ok(),
        // `BOTH_UNSTEERED`: both ends with "Adaptive video" off — every share at the
        // fixed rung nobody steers.
        sharer_adaptive: unsteered(),
        watcher_adaptive: unsteered(),
        ..Scenario::new(via, pair.a.clone(), secs)
    }
}

fn unsteered() -> Vec<(u64, bool)> {
    match std::env::var("BOTH_UNSTEERED") {
        Ok(_) => vec![(0, false)],
        Err(_) => Vec::new(),
    }
}

/// The engine's own account of a share, second by second: `(ms, rung kbit/s, rung fps,
/// verified kbit/s, holding)`.
fn rungs(out: &Outcome) -> Vec<(u32, u32, f32, u32, bool)> {
    out.accounts
        .iter()
        .filter(|(_, line)| line.starts_with("screen uplink: steered"))
        .filter_map(|(at, line)| {
            let verified = line
                .split("link shown to carry ")
                .nth(1)?
                .split(" kbit/s")
                .next()?
                .parse()
                .ok()?;
            let rung = line.split("; rung ").nth(1)?;
            let kbps = rung
                .split(" (")
                .nth(1)?
                .split(" kbit/s")
                .next()?
                .parse()
                .ok()?;
            let fps = rung
                .split(" fps); last")
                .next()?
                .rsplit(", ")
                .next()?
                .parse()
                .ok()?;
            Some((*at, kbps, fps, verified, line.contains(", holding")))
        })
        .collect()
}

fn median<T: Copy + PartialOrd>(mut v: Vec<T>) -> Option<T> {
    v.sort_by(|a, b| a.partial_cmp(b).expect("comparable"));
    v.get(v.len() / 2).copied()
}

/// One direction of a run, summed up.
#[derive(Clone, Debug)]
struct Summary {
    /// Its first frame at the far end, ms after it started.
    first: Option<u32>,
    /// The far end, over the steady window: frames a second, and how old half and nine in
    /// ten of them were when shown.
    fps: f64,
    p50: u32,
    p90: u32,
    /// Frames a second its screen encoder made over the same window: what the far end
    /// was sent, against what it showed.
    made_fps: f64,
    /// Sizes shown over the steady window (longer side): least and most.
    width: Option<(u32, u32)>,
    /// When the far end was first shown the source's full size, ms after it started.
    full_at: Option<u32>,
    /// The engine's own account over the steady window: the rung (kbit/s, fps) and the
    /// verified rate (kbit/s) it was at for the most part, and the seconds it held.
    rung: Option<(u32, f32)>,
    verified: Option<u32>,
    holding: usize,
    /// Its voice at the far end: lateness of the clicks over the steady window (p50, p90,
    /// worst), and the worst while the shares opened.
    voice: (u32, u32, u32),
    opening_voice: u32,
    /// Keyframes its screen encoder was asked for over the whole share, and what a frame
    /// cost it to encode over the steady window (median, ms).
    forced: u32,
    encode_ms: Option<f32>,
    /// What this end's own link carried over the steady window, kbit/s: up, and down.
    link: Option<(u32, u32)>,
    /// How late its voice tick ran over the steady window (see [`tick_lateness`]).
    tick: Option<(f64, f64, f64, f64, u32)>,
}

fn summary(out: &Outcome, started: u32, full: u32, (from, to): (u32, u32)) -> Summary {
    let steady = out.window(from, to);
    let widths: Vec<u32> = out
        .widths
        .iter()
        .filter(|(at, _)| (from..to).contains(at))
        .map(|(_, w)| *w)
        .collect();
    let accounts: Vec<_> = rungs(out)
        .into_iter()
        .filter(|(at, ..)| (from..to).contains(at))
        .collect();
    let clicks = out.clicks_late(from, to);
    Summary {
        first: out.ages.first().map(|(at, _)| at.saturating_sub(started)),
        fps: steady.fps,
        p50: steady.p50,
        p90: steady.p90,
        made_fps: out.made(1, from, to).0,
        width: widths
            .iter()
            .min()
            .copied()
            .zip(widths.iter().max().copied()),
        full_at: out
            .widths
            .iter()
            .find(|(_, w)| *w >= full)
            .map(|(at, _)| at.saturating_sub(started)),
        rung: median(
            accounts
                .iter()
                .map(|(_, kbps, fps, ..)| (*kbps, *fps))
                .collect(),
        ),
        verified: median(accounts.iter().map(|(_, _, _, v, _)| *v).collect()),
        holding: accounts.iter().filter(|a| a.4).count(),
        voice: (
            percentile(&clicks, 0.5),
            percentile(&clicks, 0.9),
            clicks.last().copied().unwrap_or(u32::MAX),
        ),
        opening_voice: out
            .clicks_late(started, from)
            .last()
            .copied()
            .unwrap_or(u32::MAX),
        forced: out.forced[1],
        encode_ms: median(
            out.made[1]
                .iter()
                .filter(|(at, ..)| (from..to).contains(at))
                .map(|(.., ms)| *ms)
                .collect(),
        ),
        link: out.link.as_ref().map(|link| {
            (
                (link.up.rate(from, to) / 1000.0) as u32,
                (link.down.rate(from, to) / 1000.0) as u32,
            )
        }),
        tick: tick_lateness(&out.ticks, from, to),
    }
}

fn fmt_tick(tick: Option<(f64, f64, f64, f64, u32)>) -> String {
    tick.map_or("-".into(), |(p50, p99, worst, over, restarts)| {
        format!(
            "{p50:.1}/{p99:.1}/{worst:.0} ms, {:.0} % over 5{}",
            over * 100.0,
            if restarts > 0 {
                format!(", {restarts} restarts")
            } else {
                String::new()
            }
        )
    })
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = |v: Option<u32>| v.map_or("-".to_string(), |v| format!("{:.1}s", v as f64 / 1e3));
        write!(
            f,
            "rung {:>11} verified {:>5} held {:>2} | {:>4.1} fps (made {:>4.1}) age {:>4}/{:>4} | width {:>9} full {:>5} \
             first {:>5} | voice p50 {:>3} p90 {:>3} max {:>4} opening {:>4} | kf {:>2} enc {} | \
             link up/down {} | tick {}",
            self.rung
                .map_or("-".into(), |(kbps, fps)| format!("{kbps}k@{fps:.0}")),
            self.verified.map_or("-".into(), |v| format!("{v}k")),
            self.holding,
            self.fps,
            self.made_fps,
            fmt_ms(self.p50),
            fmt_ms(self.p90),
            self.width
                .map_or("-".into(), |(lo, hi)| format!("{lo}-{hi}")),
            ms(self.full_at),
            ms(self.first),
            fmt_ms(self.voice.0),
            fmt_ms(self.voice.1),
            fmt_ms(self.voice.2),
            fmt_ms(self.opening_voice),
            self.forced,
            self.encode_ms
                .map_or("-".into(), |ms| format!("{ms:.1} ms")),
            self.link
                .map_or("-".into(), |(up, down)| format!("{up}/{down}k")),
            fmt_tick(self.tick),
        )
    }
}

/// A run, and each direction of it that was shared: `[A's, B's]`.
async fn measure(
    pair: &Pair,
    via: Via,
    content: Picture,
    who: Who,
    secs: u64,
    steady: (u32, u32),
) -> [Option<Summary>; 2] {
    let full = content.1 .0.max(content.1 .1) as u32;
    if who == Who::Parallel {
        let calls = [Who::A, Who::B].map(|who| scenario(pair, via, content, who, secs));
        let (a, b) = tokio::join!(run_ends(&calls[0]), run_ends(&calls[1]));
        let started = [A_AT, B_AT].map(|at| at as u32);
        return [
            Some(summary(&a[0], started[0], full, steady)),
            Some(summary(&b[1], started[1], full, steady)),
        ];
    }
    let outs = run_ends(&scenario(pair, via, content, who, secs)).await;
    let mut out = [None, None];
    for (e, o) in outs.iter().enumerate() {
        if who.shares()[e] {
            out[e] = Some(summary(o, [A_AT, B_AT][e] as u32, full, steady));
        } else {
            // The end that only watches: what its link carried for the other's share — its
            // own voice and its reports up, the share down — and how its voice tick ran.
            println!(
                "     {} watching: link up/down {} | tick {}",
                ["A", "B"][e],
                o.link.as_ref().map_or("-".into(), |link| format!(
                    "{}/{}k",
                    (link.up.rate(steady.0, steady.1) / 1000.0) as u32,
                    (link.down.rate(steady.0, steady.1) / 1000.0) as u32
                )),
                fmt_tick(tick_lateness(&o.ticks, steady.0, steady.1))
            );
        }
    }
    out
}

/// Every pair of links, each end sharing alone and then both at once, and each direction
/// read against itself alone. Asserts nothing: the gates below are what this measured.
/// `BOTH` (a pair's name), `BOTH_VIA` (`ws`, `quic`, or both unless set), `BOTH_CONTENT`
/// (`busy`: a moving 1280×720 picture; `still`: a still 1920×1080 menu; both unless set;
/// `busy1080` by name),
/// `BOTH_SECS` (45), `BOTH_WHO` (`a`, `b`, `alone`, `both`, `2call` — see [`Who::Parallel`]
/// — or `control`, the last two; `none`, a voice call; all four unless set),
/// `BOTH_REPEAT` (1), `BOTH_VERBOSE` for each engine's own account second by second,
/// `BOTH_LINK=<up>,<down>` for a pair "custom" with that link at A, `BOTH_UNSTEERED` for
/// "Adaptive video" off at both ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "an instrument: run in release with --ignored --nocapture --test-threads=1"]
async fn two_way_table() {
    let env = |k: &str| std::env::var(k).ok();
    let secs: u64 = env("BOTH_SECS").and_then(|s| s.parse().ok()).unwrap_or(45);
    let steady = (25_000.min(secs as u32 * 500), secs as u32 * 1000);
    let only = env("BOTH").unwrap_or_default();
    let repeat: usize = env("BOTH_REPEAT").and_then(|s| s.parse().ok()).unwrap_or(1);
    let whos: Vec<Who> = match env("BOTH_WHO").as_deref() {
        Some("a") => vec![Who::A],
        Some("b") => vec![Who::B],
        Some("both") => vec![Who::Both],
        Some("alone") => vec![Who::A, Who::B],
        Some("2call") => vec![Who::Parallel],
        Some("control") => vec![Who::Parallel, Who::Both],
        Some("none") => vec![Who::Nobody],
        _ => vec![Who::A, Who::B, Who::Parallel, Who::Both],
    };
    let vias: Vec<(Via, &str)> = match env("BOTH_VIA").as_deref() {
        Some("ws") => vec![(Via::WebSocket, "ws")],
        Some("quic") => vec![(Via::Quic, "quic")],
        _ => vec![(Via::Quic, "quic"), (Via::WebSocket, "ws")],
    };
    let contents: Vec<(Picture, &str)> = match env("BOTH_CONTENT").as_deref() {
        Some("busy") => vec![((Content::Busy, (1280, 720)), "busy")],
        Some("still") => vec![((Content::Menu, (1920, 1080)), "still")],
        Some("busy1080") => vec![((Content::Busy, (1920, 1080)), "b1080")],
        _ => vec![
            ((Content::Busy, (1280, 720)), "busy"),
            ((Content::Menu, (1920, 1080)), "still"),
        ],
    };
    println!(
        "steady window {:.0}-{:.0} s; A shares at {:.0} s, B at {:.0} s",
        steady.0 as f64 / 1e3,
        steady.1 as f64 / 1e3,
        A_AT as f64 / 1e3,
        B_AT as f64 / 1e3
    );
    for pair in pairs().iter().filter(|p| p.name.contains(only.as_str())) {
        for (via, via_name) in &vias {
            for (content, content_name) in &contents {
                for _ in 0..repeat {
                    let mut rows: Vec<(&str, &str, Summary)> = Vec::new();
                    for who in &whos {
                        let [a, b] = measure(pair, *via, *content, *who, secs, steady).await;
                        let label = who.label();
                        rows.extend(a.map(|s| ("A", label, s)));
                        rows.extend(b.map(|s| ("B", label, s)));
                    }
                    rows.sort_by_key(|(side, ..)| *side);
                    for (side, label, s) in rows {
                        println!(
                            "ROW {:<5} {via_name:<4} {content_name:<5} {side} {label:<5} {s}",
                            pair.name
                        );
                    }
                    // Other work on this machine moves these figures; say how much there was.
                    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
                    println!("     load average {}", load.trim());
                }
            }
        }
    }
}

/// **Both ends sharing at once, through one small connection, both stay live.** A's link
/// is 800 kbit/s each way: its share, and its reports on B's, leave through it; B's share,
/// and B's reports on A's, arrive through it. Each share must still move and be close to
/// real time, and each end's voice reach the other. Small and loose, as
/// `a_share_through_a_slow_uplink_stays_live` is, for a debug build on a shared machine:
/// what is told apart is a share that moves from one that has stopped, or a voice that has
/// queued behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_ends_sharing_through_a_slow_link_stay_live() {
    let out = run_ends(&Scenario {
        watcher_shares_at_ms: Some(0),
        machines: true,
        ..Scenario::new(
            Via::WebSocket,
            Some(LinkSpec {
                down: vec![(0, 800_000)],
                ..LinkSpec::up(800_000)
            }),
            16,
        )
    })
    .await;
    for (who, out) in [
        "A's (out through 800 kbit/s)",
        "B's (in through 800 kbit/s)",
    ]
    .into_iter()
    .zip(&out)
    {
        let steady = out.window(5_000, 16_000);
        let clicks = out.clicks_late(4_000, 16_000);
        eprintln!(
            "{who} share: {} frames after warm-up ({:.1} fps), age p50 {} ms, p90 {} ms, worst {} \
             ms; its voice clicks late by {clicks:?} ms",
            steady.frames, steady.fps, steady.p50, steady.p90, steady.worst
        );
        assert!(
            steady.fps >= 3.0,
            "{who} share stopped moving: {:.1} frames a second reached the far end",
            steady.fps
        );
        assert!(
            steady.p90 <= 1200,
            "{who} share is in the past: p90 {} ms (worst {} ms)",
            steady.p90,
            steady.worst
        );
        assert!(
            clicks.len() >= 6 && percentile(&clicks, 0.9) <= 700,
            "{who} voice is queued behind the video: clicks arrived {clicks:?} ms late"
        );
    }
}

// ── Gates ───────────────────────────────────────────────────────────────────────────
//
// Each is one call in which both ends share a moving 1280×720 picture, from 1 s and 2 s,
// held over its last twenty seconds to what `two_way_table` measured of the same call
// with one end sharing (and of two such calls at once, and of one end sharing through
// what the other's traffic leaves of its link). The figures beside each bound are those
// measurements; see the report this round was written for.

/// Both ends sharing through `pair`, over QUIC: `[A's share, B's share]`.
async fn both_share(pair: &str, via: Via) -> [Summary; 2] {
    let pair = pairs()
        .into_iter()
        .find(|p| p.name == pair)
        .expect("a named pair");
    let busy = (Content::Busy, (1280, 720));
    let [a, b] = measure(&pair, via, busy, Who::Both, 45, (25_000, 45_000)).await;
    let (a, b) = (a.expect("A shared"), b.expect("B shared"));
    eprintln!("{} both ways:\n  A {a}\n  B {b}", pair.name);
    [a, b]
}

/// The rung a summary was at for the most part, kbit/s (0 if the engine never said).
fn kbps(s: &Summary) -> u32 {
    s.rung.map_or(0, |(kbps, _)| kbps)
}

/// What every direction of every pair is held to besides its own bounds: the voice of
/// each end on time at the other (measured both ways, p90 of the clicks: 50–93 ms on QUIC,
/// 62–92 on WebSocket, against 41–84 and 73–84 alone), and the picture not in the past.
fn live(who: &str, s: &Summary, age_p90: u32) {
    assert!(
        s.voice.1 <= 150,
        "{who}: voice late p90 {} ms (worst {}): {s}",
        s.voice.1,
        s.voice.2
    );
    assert!(s.p90 <= age_p90, "{who}: frames p90 {} ms old: {s}", s.p90);
    // (None was in any run; one would be a far end that lost its place once.)
    assert!(
        s.forced <= 1,
        "{who}: {} keyframes asked for: {s}",
        s.forced
    );
}

/// **Both ends sharing on roomy links each get thirty frames a second**, as one end alone
/// does (`gate_a_fast_uplink_gets_thirty_frames_a_second`). 10 Mbit/s each way at each
/// end. Alone: 6 Mb/s @ 30, 29.2–29.9 fps. Both, both ways: 6 Mb/s @ 30 in every run,
/// 28.8–29.6 fps (24.8 and 25.5 once, with another call's rig loading this machine); frames
/// p90 181–326 ms old against 168–184 alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_both_ends_sharing_on_roomy_links_each_get_thirty_frames_a_second() {
    for (who, s) in ["A", "B"]
        .into_iter()
        .zip(both_share("10m", Via::Quic).await)
    {
        assert!(kbps(&s) >= 4_500, "{who}: not at a rung at thirty: {s}");
        assert!(s.fps >= 24.0, "{who}: {:.1} frames a second: {s}", s.fps);
        live(who, &s, 450);
    }
}

/// **On 3 Mbit/s each way, both ends keep what one alone gets**: 2.2 Mb/s @ 20 alone in
/// every run; both ways 2.2 Mb/s @ 20 in fifteen of sixteen directions measured (1.6 in
/// one, with the engine as it was before `media::codec_work`: a lingering queue trimmed,
/// the controller's own variance on a link just over the rung), 18.5–19.7 fps; frames p90
/// 259–374 ms old against 224–330 alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_both_ends_sharing_on_3_mbit_links_keep_the_rung_one_alone_gets() {
    for (who, s) in ["A", "B"]
        .into_iter()
        .zip(both_share("3m", Via::Quic).await)
    {
        assert!(
            kbps(&s) >= 1_600,
            "{who}: more than a rung below alone: {s}"
        );
        assert!(s.fps >= 17.0, "{who}: {:.1} frames a second: {s}", s.fps);
        live(who, &s, 500);
    }
}

/// **A home line at one end (6 down, 1.5 up) carries both shares.** B's share comes in
/// through A's 6 Mbit/s and is steered by reports going out through A's 1.5, which A's
/// own share fills: B keeps what it gets alone (3–4.5 Mb/s, 18–30 fps, either way). A's
/// share has what its uplink leaves once B's reports and the transport's acknowledgements
/// of B's share are on it — 63 kbit/s of it on QUIC, measured — and that is just under
/// what the 1.15 Mb/s rung needs: alone 1.15 Mb/s @ 20; one end sharing through 1.437
/// Mbit/s (the same link less that) 800 kb/s @ 15, three runs of three; both ways 800 kb/s
/// @ 15 in four runs of six, 1.15 Mb/s @ 20 in one, 550 kb/s @ 15 in one (verified 456k,
/// a cut the controller makes now and then near a rung), 10.9–19.4 fps. **A rung under what
/// A gets alone is not a regression**: it is this link's arithmetic, and A is held to the
/// share that link leaves it (the "physics" control in `two_way_table`) less the one rung
/// of the controller's own variance seen, not to its one-way rung. (On WebSocket, whose
/// acknowledgements cost less, A kept 1.15 Mb/s @ 20 both ways.) B: 3–4.5 Mb/s, frames p90
/// 226–342 ms old in every run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_a_home_line_carries_both_shares() {
    let [a, b] = both_share("asym", Via::Quic).await;
    assert!(kbps(&a) >= 550, "A: below what its link leaves it: {a}");
    assert!(a.fps >= 10.0, "A: {:.1} frames a second: {a}", a.fps);
    assert!(kbps(&b) >= 3_000, "B: below what it gets alone: {b}");
    assert!(b.fps >= 15.0, "B: {:.1} frames a second: {b}", b.fps);
    live("A", &a, 500);
    live("B", &b, 500);
}

/// **One small connection (800 kbit/s each way at A) carries both shares.** B's share,
/// in through it beside A's reports on it: alone 550 kb/s @ 15 (380 once); both ways 550
/// kb/s @ 15 in four runs of six and 260 kb/s @ 10 in two (12.8–14.4 and 10.1–10.2 fps) —
/// the same physics as A's below, from the other side, and held to the same control. A's,
/// out through it beside B's reports and their acknowledgements (35 kbit/s on QUIC): alone
/// 550 kb/s @ 15; through 765 kbit/s one way (the same link less that) 260–380 kb/s @ 10,
/// 10.0–10.2 fps; both ways 380 kb/s @ 10 in every run, 9.5–11.7 fps. (The 550 rung both
/// ways is a standing queue: the voice 28–62 ms late for ten seconds, and trimmed.) **A rung
/// under what A gets alone is not a regression**: held to the physics control, not to the
/// one-way rung. (On WebSocket A kept 550 kb/s @ 15 both ways.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_one_small_connection_carries_both_shares() {
    let [a, b] = both_share("800k", Via::Quic).await;
    assert!(kbps(&a) >= 260, "A: below what its link leaves it: {a}");
    assert!(a.fps >= 8.0, "A: {:.1} frames a second: {a}", a.fps);
    assert!(kbps(&b) >= 260, "B: below what its link leaves it: {b}");
    assert!(b.fps >= 9.0, "B: {:.1} frames a second: {b}", b.fps);
    live("A", &a, 600);
    live("B", &b, 600);
}

/// **The voice tick keeps time while both ends share.** Each end's 20 ms voice tick, read
/// by when the engine asks its microphone for each frame ([`tick_lateness`]), in a call in
/// which both share a moving 1280×720 picture at the top rung — every end encoding thirty
/// frames a second and decoding the other's thirty — held to the same call with nobody
/// sharing, measured just before it on the same machine: under 1 % of ticks more than 5 ms
/// late, a 99th percentile no more than a millisecond and a half over the voice call's,
/// and the cadence never given up. Each end on four workers, as the app's engine is.
///
/// Measured: the voice call 0.3–0.7 ms median, p99 0.8–1.1, none over 5 ms; both sharing
/// with the codec work on the runtime's workers (as through v0.1.68), 19–26 % over 5 ms,
/// p99 15–32 ms, worst 21–52 — every late tick inside an encode or a decode, and a bare
/// 20 ms timer on the same runtime as late (`media::offload`); this gate failed there
/// (22 %). With the codec work on threads of its own, p99 1.0–1.1, none over 5 ms.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_the_voice_tick_keeps_time_while_both_ends_share() {
    let open = Pair {
        name: "open",
        a: None,
        b: None,
    };
    let busy = (Content::Busy, (1280, 720));
    let ticks = |outs: &[Outcome; 2], (from, to): (u32, u32)| {
        [0, 1].map(|e| tick_lateness(&outs[e].ticks, from, to).expect("ticks"))
    };
    let quiet = ticks(
        &run_ends(&scenario(&open, Via::Quic, busy, Who::Nobody, 15)).await,
        (5_000, 15_000),
    );
    let window = (12_000, 30_000);
    let outs = run_ends(&scenario(&open, Via::Quic, busy, Who::Both, 30)).await;
    let sharing = ticks(&outs, window);
    for e in 0..2 {
        let who = ["A", "B"][e];
        let s = summary(&outs[e], [A_AT, B_AT][e] as u32, 1280, window);
        eprintln!(
            "{who}: voice call {} | both sharing {} | {s}",
            fmt_tick(Some(quiet[e])),
            fmt_tick(Some(sharing[e]))
        );
        // (A share at the top rung, both ways, or this proves nothing.)
        assert!(
            s.made_fps >= 24.0 && s.fps >= 24.0,
            "{who}: not a share at thirty frames a second: {s}"
        );
        let (_, p99, worst, over, restarts) = sharing[e];
        assert!(
            over < 0.01,
            "{who}: {:.1} % of voice ticks more than 5 ms late (p99 {p99:.1}, worst {worst:.0} ms)",
            over * 100.0
        );
        assert!(
            p99 <= quiet[e].1 + 1.5,
            "{who}: voice tick p99 {p99:.1} ms against {:.1} with nobody sharing",
            quiet[e].1
        );
        assert_eq!(restarts, 0, "{who}: the voice cadence was given up");
    }
}
