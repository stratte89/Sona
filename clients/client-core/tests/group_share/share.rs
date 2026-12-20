//! The group media engine in a call, debug build: the cross-section CI runs (a few calls,
//! each a few seconds of share), wide bounds — it catches a share that does not reach its
//! viewers, a member on 0.1.69 sent anything but voice, a leg that does not come back.
//! The measured gates are `gates.rs` (release, ignored).

use std::sync::Arc;

use client_core::groupshare::api::Layer;
use client_core::media::video;

use super::baseline::{breaches, home, SHARE_DEBUG};
use super::engine::GroupMedia;
use super::look::{first_full, full, shown, thumbs, viewer_line};
use super::mesh::{run_mesh, Action, MemberSpec, MeshSpec, Via, Voice069};
use super::riglock;

/// Three members; the first shares from 2 s; one viewer watches it on stage, the other as
/// a thumbnail. Both see it within a few seconds, each on its layer, and everyone's voice
/// stays within a voice-only call's bounds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_share_reaches_each_viewer_on_its_layer() {
    let _rig = riglock::take("group_share share basic").await;
    let engine = GroupMedia::new();
    engine.show(2, 0, Layer::Thumb);
    let members = (0..3)
        .map(|i| MemberSpec::new(engine.clone(), home(i, 10_000_000)))
        .collect();
    let spec = MeshSpec::new(Via::Quic, members, 14)
        .at(2_000, Action::Share(0, true))
        .at(
            2_000,
            Action::Call(Arc::new(|c| {
                c.members[0]
                    .toggles
                    .screen_audio_on
                    .store(true, std::sync::atomic::Ordering::Relaxed)
            })),
        );
    let out = run_mesh(spec).await;
    let w = (6_000, 13_500);
    for v in [1, 2] {
        eprintln!("{}", viewer_line(&out, v, 0, w));
    }
    for (at, line) in &out.members[0].stats {
        eprintln!("[{at:>6}] m0: {line}");
    }
    let on_stage = shown(&out, 1, 0, w);
    assert!(
        full(&on_stage).len() >= 10,
        "m1 watches m0 on stage: {} full frames",
        full(&on_stage).len()
    );
    let first = first_full(&out, 1, 0, 2_000).expect("a full frame");
    assert!(first < 6_000, "first full frame at {first} ms");
    let thumb = shown(&out, 2, 0, w);
    assert!(
        full(&thumb).is_empty() && thumbs(&thumb).len() >= 4,
        "m2 watches m0 as a thumbnail: {} full, {} thumbnails",
        full(&thumb).len(),
        thumbs(&thumb).len()
    );
    // The share's sound: to the viewer on the full stream, never to the thumbnail's.
    let sound = |v: usize| {
        let sa = out.members[v].frames.share_audio.lock().unwrap();
        sa.get("m0").copied().unwrap_or(0)
    };
    eprintln!("share sound frames: m1 {}, m2 {}", sound(1), sound(2));
    assert!(sound(1) >= 200, "m1 hears m0's share: {}", sound(1));
    assert_eq!(sound(2), 0, "m2, on the thumbnail, does not");
    let up = out.mesh_up_at().unwrap();
    let bad = breaches(&out, (up + 2000, 13_500), &SHARE_DEBUG);
    assert!(bad.is_empty(), "voice:\n{}", bad.join("\n"));
}

/// A member on 0.1.69 beside two on the engine, one of whom shares: it hears everyone and
/// is heard, and its legs carry voice and nothing else — the sharer's leg to it never had a
/// video path, and sent no cell that is not a voice frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_on_0_1_69_gets_voice_and_nothing_else() {
    let _rig = riglock::take("group_share share mixed").await;
    let engine = GroupMedia::new();
    let members = (0..3)
        .map(|i| {
            if i == 2 {
                MemberSpec::new(Arc::new(Voice069), home(i, 10_000_000))
            } else {
                MemberSpec::new(engine.clone(), home(i, 10_000_000))
            }
        })
        .collect();
    let spec = MeshSpec::new(Via::WebSocket, members, 12).at(2_000, Action::Share(0, true));
    let out = run_mesh(spec).await;
    eprintln!("{}", out.table((5_000, 11_500)));
    assert!(
        full(&shown(&out, 1, 0, (5_000, 11_500))).len() >= 10,
        "the capable viewer sees the share"
    );
    let up = out.mesh_up_at().unwrap();
    let bad = breaches(&out, (up + 2000, 11_500), &SHARE_DEBUG);
    assert!(bad.is_empty(), "voice:\n{}", bad.join("\n"));
    for m in [0, 1] {
        let leg = out.members[m]
            .stats
            .iter()
            .find(|(_, l)| l.starts_with("group leg to m2:"))
            .map(|(_, l)| l.clone())
            .expect("the leg's account");
        eprintln!("m{m}: {leg}");
        assert!(
            leg.contains(" 0 control cells, 0 share-audio cells; voice only"),
            "m{m}'s leg to the 0.1.69 member: {leg}"
        );
    }
}

/// A share stopped and started again, and a viewer whose legs drop and are re-made while
/// it runs: the viewers' tiles come down at the stop, the share comes back, and the viewer
/// that lost its legs is told the share again on the new ones and sees it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_share_survives_a_restart_and_a_viewers_new_legs() {
    let _rig = riglock::take("group_share share restart").await;
    let engine = GroupMedia::new();
    let members = (0..3)
        .map(|i| MemberSpec::new(engine.clone(), home(i, 10_000_000)))
        .collect();
    let spec = MeshSpec::new(Via::Quic, members, 32)
        .at(1_000, Action::Share(0, true))
        .at(6_000, Action::Share(0, false))
        .at(8_000, Action::Share(0, true))
        .at(12_000, Action::Outage(2, true))
        .at(21_500, Action::Up(2, Some(10_000_000)))
        .at(21_500, Action::Down(2, Some(20_000_000)))
        .at(22_000, Action::Relink(2));
    let out = run_mesh(spec).await;
    for v in [1, 2] {
        eprintln!("{}", viewer_line(&out, v, 0, (24_000, 31_500)));
    }
    let offs = out.members[1].frames.offs.lock().unwrap().clone();
    assert!(
        offs.iter()
            .any(|(at, k, _)| (6_000..8_000).contains(at) && k == "m0"),
        "m1 told the share stopped: {offs:?}"
    );
    assert!(
        first_full(&out, 1, 0, 8_000).is_some_and(|at| at < 12_000),
        "m1 sees the restarted share"
    );
    let back = out.connected_at(2, 0, 22_000);
    assert!(back.is_some(), "m2's new leg to m0");
    let full_again = first_full(&out, 2, 0, 22_000);
    assert!(
        full_again.is_some_and(|at| at < 29_000),
        "m2 sees the share on its new leg: {full_again:?}"
    );
}

/// The software encoder, every access unit behind an access-unit delimiter and an SEI, as
/// hardware encoders write them (Media Foundation's commonly; some VA-API and NVENC set-ups).
struct DelimiterFirst(video::Encoder);

impl video::H264Encode for DelimiterFirst {
    fn encode(&mut self, frame: &video::Frame) -> Result<Vec<u8>, String> {
        let au = self.0.encode(frame)?;
        if au.is_empty() {
            return Ok(au);
        }
        // AUD (primary_pic_type 7), then a user-data SEI: a UUID and one byte.
        let mut out = vec![0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x06, 0x05, 17];
        out.extend_from_slice(b"HardwareEncoder!");
        out.extend_from_slice(&[0x2a, 0x80]);
        out.extend_from_slice(&au);
        Ok(out)
    }

    fn force_keyframe(&mut self) {
        self.0.force_keyframe();
    }

    fn set_rate(&mut self, bitrate: u32, fps: f32) {
        self.0.set_rate(bitrate, fps);
    }
}

/// A sharer whose encoder opens every keyframe with a delimiter: both viewers get the full
/// stream. (Read by its first unit, each of its keyframes was a delta frame, and a viewer is
/// sent nothing of the full stream until a keyframe: no viewer ever got a picture.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_share_whose_keyframes_open_with_a_delimiter_reaches_its_viewers() {
    let _rig = riglock::take("group_share share delimiter").await;
    let engine = GroupMedia::with_encoders(Arc::new(|content| {
        video::Encoder::realtime(content)
            .ok()
            .map(|e| Box::new(DelimiterFirst(e)) as Box<dyn video::H264Encode>)
    }));
    let members = (0..3)
        .map(|i| MemberSpec::new(engine.clone(), home(i, 10_000_000)))
        .collect();
    let spec = MeshSpec::new(Via::Quic, members, 12).at(1_000, Action::Share(0, true));
    let out = run_mesh(spec).await;
    let w = (6_000, 11_500);
    for v in [1, 2] {
        eprintln!("{}", viewer_line(&out, v, 0, w));
    }
    for (at, line) in out.members[0].stats.iter().filter(|(at, _)| *at < 8_000) {
        eprintln!("[{at:>6}] m0: {line}");
    }
    for v in [1, 2] {
        // Any at all is the point (misread keyframes gave none); how many a debug build's
        // software encoder makes in five seconds is the machine's business.
        let h = full(&shown(&out, v, 0, w)).len();
        assert!(h >= 3, "m{v} watches m0 on stage: {h} full frames");
        let first = first_full(&out, v, 0, 1_000);
        assert!(
            first.is_some_and(|at| at < 6_000),
            "m{v}'s first full frame at {first:?} ms"
        );
    }
}

/// A share whose only viewer left, stopped, then started again for a member who joined
/// meanwhile: the first thumbnail and the first full-stream frame that member sees were
/// captured after the new share began — never a picture kept from the old one (by the
/// encoder, or by the capture that ran on after it), which may have been another window.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_share_never_opens_with_a_picture_from_the_last_one() {
    let _rig = riglock::take("group_share share stale").await;
    let engine = GroupMedia::new();
    let members = vec![
        MemberSpec::new(engine.clone(), home(0, 10_000_000)),
        MemberSpec::new(engine.clone(), home(1, 10_000_000)),
        MemberSpec::new(engine.clone(), home(2, 10_000_000)).joins_at(8_000),
    ];
    const B: u32 = 12_000;
    let spec = MeshSpec::new(Via::Quic, members, 18)
        .at(1_000, Action::Share(0, true))
        .at(6_000, Action::Leave(1))
        .at(7_000, Action::Share(0, false))
        .at(u64::from(B), Action::Share(0, true));
    let out = run_mesh(spec).await;
    eprintln!("{}", viewer_line(&out, 1, 0, (2_000, 6_000)));
    eprintln!("{}", viewer_line(&out, 2, 0, (B, 17_500)));
    let seen = shown(&out, 2, 0, (0, u32::MAX));
    let captured = |s: &super::video::Shown| s.age.map(|age| s.at - age);
    for (what, first) in [
        ("thumbnail", thumbs(&seen).first().copied()),
        ("full-stream frame", full(&seen).first().copied()),
    ] {
        let first = first.unwrap_or_else(|| panic!("m2 was shown no {what} of m0"));
        eprintln!(
            "m2's first {what}: at {} ms, captured at {:?} ms",
            first.at,
            captured(&first)
        );
        assert!(
            captured(&first).is_some_and(|at| at + 50 >= B),
            "m2's first {what} of the share begun at {B} ms was captured at {:?} ms",
            captured(&first)
        );
    }
}

/// A member that never learnt the sharer's caps from an offer (its join raced the offers):
/// the sharer, which knows it capable, says its share on their leg, the member's engine is
/// shown capable by that control cell (`Capable`), and from there it asks for the share and
/// sees it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_shown_capable_by_its_control_cells_gets_the_share() {
    let _rig = riglock::take("group_share share capable").await;
    let engine = GroupMedia::deaf(vec![1]);
    let members = (0..3)
        .map(|i| MemberSpec::new(engine.clone(), home(i, 10_000_000)))
        .collect();
    let spec = MeshSpec::new(Via::Quic, members, 12).at(1_000, Action::Share(0, true));
    let out = run_mesh(spec).await;
    eprintln!("{}", viewer_line(&out, 1, 0, (6_000, 11_500)));
    let proved = out.members[1]
        .events
        .iter()
        .any(|(_, e)| format!("{e:?}").contains("Capable m0"));
    assert!(proved, "m1 was shown m0 capable by its control cells");
    assert!(
        full(&shown(&out, 1, 0, (6_000, 11_500))).len() >= 10,
        "and sees its share"
    );
}
