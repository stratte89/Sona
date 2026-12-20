//! The harness's controls, each exercised with voice so they are known to work before the
//! group media engine needs them: a member joining at t, one leaving (and coming back), a
//! viewer's downlink dropping and recovering mid-call, and a call mixing engines (the seam
//! the group media engine plugs into, with a 0.1.69 member in it).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::baseline::{breaches, home, DEBUG};
use super::mesh::{
    run_mesh, Action, Engine, EngineFuture, MemberRun, MemberSpec, MeshSpec, Via, Voice069,
};
use super::riglock;

const UP: u64 = 3_000_000;

/// A fourth member joins at 5 s: within a few seconds everyone hears it and it hears
/// everyone, on time, and the three already talking are not disturbed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_joining_mid_call_hears_and_is_heard_by_all() {
    let _rig = riglock::take("group_share join").await;
    let members = (0..4)
        .map(|i| {
            let m = MemberSpec::new(Arc::new(Voice069), home(i, UP));
            if i == 3 {
                m.joins_at(5_000)
            } else {
                m
            }
        })
        .collect();
    let out = run_mesh(MeshSpec::new(Via::Quic, members, 13)).await;
    let joined = out.members[3].stints[0].0;
    eprintln!("{}", out.table((joined + 2000, 12_500)));
    for m in 0..3 {
        for (a, b) in [(m, 3), (3, m)] {
            let at = out.connected_at(a, b, joined).expect("connected");
            assert!(
                at - joined < 3000,
                "m{a} heard m{b} {} ms after the join",
                at - joined
            );
        }
    }
    let bad = breaches(&out, (joined + 2000, 12_500), &DEBUG);
    assert!(bad.is_empty(), "after the join:\n{}", bad.join("\n"));
    // The three before, through the join: nothing worse than a settled call.
    let up = out.mesh_up_at().unwrap();
    let bad = breaches(&out, (up + 2000, joined + 2000), &DEBUG);
    assert!(bad.is_empty(), "across the join:\n{}", bad.join("\n"));
}

/// A member hangs up at 5 s: the others are told within a second or two and its legs go
/// quiet; it comes back at 8 s and is heard again; the rest talk on throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_leaving_is_reported_gone_and_can_come_back() {
    let _rig = riglock::take("group_share leave").await;
    let members = (0..4)
        .map(|i| MemberSpec::new(Arc::new(Voice069), home(i, UP)))
        .collect();
    let spec = MeshSpec::new(Via::WebSocket, members, 15)
        .at(5_000, Action::Leave(1))
        .at(8_000, Action::Join(1));
    let out = run_mesh(spec).await;
    let stints = out.members[1].stints.clone();
    assert_eq!(stints.len(), 2, "{stints:?}");
    let (left, back) = (stints[0].1, stints[1].0);
    for m in [0, 2, 3] {
        let gone = out.left_at(m, 1, left).expect("told m1 left");
        assert!(gone - left < 2000, "m{m} told {} ms after", gone - left);
        let again = out.connected_at(m, 1, back).expect("m1 heard again");
        assert!(
            again - back < 3000,
            "m{m} heard m1 {} ms after it came back",
            again - back
        );
        // Its legs carried nothing while it was away.
        let (up, down) = out.leg_bps(m, 1, (left + 1000, back - 1000));
        assert!(
            up < 1000.0 && down < 1000.0,
            "m{m}>m1 {up}/{down} b/s while away"
        );
    }
    let w = (back + 2000, 14_500);
    eprintln!("{}", out.table(w));
    let bad = breaches(&out, w, &DEBUG);
    assert!(bad.is_empty(), "after it came back:\n{}", bad.join("\n"));
    // The other three, through it all.
    let up = out.mesh_up_at().unwrap();
    for a in [0, 2, 3] {
        for b in [0, 2, 3] {
            if a != b {
                let v = out.voice(a, b, (up + 2000, 14_500));
                assert!(v.loss() < 0.03 && v.p90 <= DEBUG.p90_ms, "{v:?}");
            }
        }
    }
}

/// One member's downlink drops below what three voices need at 5 s (a bufferbloated
/// 200 kb/s, nothing dropped) and recovers at 9 s: that member hears the others late and
/// broken while it lasts and fine after; nobody else notices.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_members_downlink_dropping_mid_call_hurts_only_that_member() {
    let _rig = riglock::take("group_share downlink").await;
    let members = (0..4)
        .map(|i| MemberSpec::new(Arc::new(Voice069), home(i, UP)))
        .collect();
    // WebSocket: on QUIC, seconds of acknowledgements held in a queue read as loss to
    // quinn, and a leg that sees 15 % loss demotes QUIC for the whole process for 15 min
    // (`quicmedia::demote_quic_media`) — every QUIC test after it in this binary would
    // fall back. The per-flow UDP way back is checked with plain UDP in `shaper_tests`.
    let spec = MeshSpec::new(Via::WebSocket, members, 16)
        .at(5_000, Action::Down(3, Some(200_000)))
        .at(9_000, Action::Down(3, Some(20_000_000)));
    let out = run_mesh(spec).await;
    eprintln!("during:\n{}", out.table((6_000, 9_000)));
    eprintln!("after:\n{}", out.table((12_000, 15_500)));
    // The slow member, while it lasts: the queue it hears through is seconds long.
    for from in 0..3 {
        let v = out.voice(from, 3, (6_500, 9_000));
        assert!(
            v.p50 > 300 || v.loss() > 0.15,
            "m3 did not notice its own downlink: {v:?}"
        );
    }
    // Everyone else, all along: as a settled call.
    let others = (out.mesh_up_at().unwrap() + 2000, 15_500);
    for from in 0..4 {
        for to in 0..3 {
            if from != to {
                let v = out.voice(from, to, others);
                assert!(
                    v.loss() < DEBUG.loss && v.p90 <= DEBUG.p90_ms,
                    "m{from}>m{to} noticed m3's downlink: {v:?}"
                );
            }
        }
    }
    // And the slow member, once it recovered.
    let bad = breaches(&out, (12_000, 15_500), &DEBUG);
    assert!(bad.is_empty(), "after recovery:\n{}", bad.join("\n"));
}

/// An engine with a different label and caps, otherwise 0.1.69's — standing in for the
/// group media engine to show the seam: which members run what, and the caps each engine
/// was told about each peer.
/// Per member key: `(peer key, caps the leg came with)`, every leg handed over.
type Told = Arc<Mutex<HashMap<String, Vec<(String, Vec<String>)>>>>;

struct Advertising {
    caps: Vec<String>,
    told: Told,
}

impl Engine for Advertising {
    fn label(&self) -> &'static str {
        "stand-in"
    }
    fn caps(&self) -> Vec<String> {
        self.caps.clone()
    }
    fn run(&self, mut m: MemberRun) -> EngineFuture {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut legs = std::mem::replace(&mut m.legs, rx);
        let (told, key) = (self.told.clone(), m.key.clone());
        tokio::spawn(async move {
            while let Some(l) = legs.recv().await {
                told.lock()
                    .unwrap()
                    .entry(key.clone())
                    .or_default()
                    .push((l.leg.peer_key.clone(), l.peer_caps.clone()));
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        Voice069.run(m)
    }
}

/// Two members on a stand-in engine advertising `gshare1`, one on 0.1.69's: every pair's
/// voice flows both ways, each engine was handed each leg with its peer's caps, and the
/// legs to the old member carry voice and nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_mixes_engines_per_member() {
    let _rig = riglock::take("group_share mixed").await;
    let told: Told = Arc::default();
    let new: Arc<dyn Engine> = Arc::new(Advertising {
        caps: vec!["gshare1".into()],
        told: told.clone(),
    });
    let members = vec![
        MemberSpec::new(new.clone(), home(0, UP)),
        MemberSpec::new(new, home(1, UP)),
        MemberSpec::new(Arc::new(Voice069), home(2, UP)),
    ];
    let out = run_mesh(MeshSpec::new(Via::Quic, members, 10)).await;
    let w = (out.mesh_up_at().unwrap() + 2000, 9_500);
    eprintln!("{}", out.table(w));
    assert_eq!(out.members[0].engine, "stand-in");
    assert_eq!(out.members[2].engine, "0.1.69");
    let bad = breaches(&out, w, &DEBUG);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    let told = told.lock().unwrap();
    let caps_of = |at: &str, peer: &str| {
        told[at]
            .iter()
            .find(|(p, _)| p == peer)
            .map(|(_, c)| c.clone())
            .expect("a leg to the peer")
    };
    assert_eq!(caps_of("m0", "m1"), vec!["gshare1".to_string()]);
    assert_eq!(caps_of("m0", "m2"), Vec::<String>::new());
    assert_eq!(caps_of("m1", "m2"), Vec::<String>::new());
    assert!(
        !told.contains_key("m2"),
        "the 0.1.69 member ran its own engine"
    );
    // What an old member's legs may carry: voice, both ways
    // (`gate_a_member_on_0_1_69_gets_voice_from_all_and_nothing_else` holds it to the same
    // figure with a share running).
    for peer in [0, 1] {
        for (a, b) in [(2, peer), (peer, 2)] {
            let (up, down) = out.leg_bps(a, b, w);
            assert!(
                up < 180_000.0 && down < 180_000.0,
                "m{a}>m{b}: {up}/{down} b/s"
            );
        }
    }
}
