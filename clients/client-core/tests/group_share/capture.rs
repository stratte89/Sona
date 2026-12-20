//! The microphone's ring and a member alone in the call (seen on real app instances).
//!
//! The call's starter rings the others and its engine runs from the ring on, ticking with
//! no one in the room; a member whose every leg dropped does the same until its pairs come
//! back. The shell's capture ring fills meanwhile (desktop: 6 frames, the oldest dropped),
//! and an engine that only starts reading once someone is here reads one frame a tick from
//! then on: the ring stays full, and that member's voice reaches every ear a ring later than
//! anyone else's for the rest of the call — 120 ms on desktop. With five release app
//! instances on one machine (2026-12-12) the starter's voice was 232–262 ms at every ear
//! against 132–187 for everyone else, and a member back from a 20 s network cut went from
//! ~160 to ~236 ms.
//! This harness never saw it: its default voice is made when the engine asks for it.

use super::baseline::home;
use super::engine::GroupMedia;
use super::mesh::{run_mesh, Action, MemberSpec, MeshOutcome, MeshSpec, Via, Voice069};
use super::riglock;

const UP: u64 = 3_000_000;

/// Median lateness (ms past the top of the second) of `from`'s clicks at `ear` from `t0` on.
fn lateness(out: &MeshOutcome, ear: usize, from: usize, t0: u32) -> u32 {
    let clicks = out.members[ear].rec.clicks.lock().unwrap();
    let mut late: Vec<u32> = clicks[from]
        .iter()
        .filter(|(at, _)| *at >= t0)
        .map(|(_, l)| *l)
        .collect();
    late.sort_unstable();
    assert!(
        late.len() >= 4,
        "m{ear} heard {} clicks of m{from}",
        late.len()
    );
    late[late.len() / 2]
}

/// m0 starts the call and waits 2 s for the others (a ring), m1 joins then; both have
/// microphones that keep time. m2, also joining then, speaks only when asked (the harness's
/// default voice: no ring, nothing can wait in it) — the reference. Neither the starter's
/// voice nor the joiner's may reach an ear later than the reference's by more than the
/// ring's cushion (two frames, ~40 ms) and a little.
///
/// Without the trim both were a ring late (debug, QUIC: 209–228 ms against 128–146 with it):
/// the starter's ring filled while it rang, the joiner's while its room join took longer
/// than the ring's 120 ms — on a real network every member's would.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn voice_is_not_held_back_by_what_the_microphone_queued_before_anyone_was_here() {
    let _rig = riglock::take("group_share capture").await;
    let members = (0..3)
        .map(|i| {
            let m = MemberSpec::new(GroupMedia::new(), home(i, UP));
            match i {
                0 => m.real_mic(),
                1 => m.real_mic().joins_at(2_000),
                _ => m.joins_at(2_000),
            }
        })
        .collect();
    let out = run_mesh(MeshSpec::new(Via::Quic, members, 10)).await;
    let t0 = 5_000;
    let cases = [
        (
            "the starter",
            lateness(&out, 1, 0, t0),
            lateness(&out, 1, 2, t0),
        ),
        (
            "a joiner",
            lateness(&out, 0, 1, t0),
            lateness(&out, 0, 2, t0),
        ),
    ];
    for (who, late, reference) in cases {
        eprintln!("{who}: {late} ms; the reference at the same ear: {reference} ms");
        assert!(
            late <= reference + 70,
            "{who}'s voice is {late} ms late, the reference's {reference} ms"
        );
    }
}

/// m0 mutes at 3 s and unmutes at 5 s (a muted engine sends silence and reads nothing; the
/// shell's capture runs on and fills its ring): from then on its voice is as fresh as the
/// reference's (m2, a voice made when asked), not a ring late for the rest of the call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn voice_after_an_unmute_is_not_held_back_by_what_the_microphone_queued_while_muted() {
    let _rig = riglock::take("group_share capture mute").await;
    let members = (0..3)
        .map(|i| {
            let m = MemberSpec::new(GroupMedia::new(), home(i, UP));
            if i < 2 {
                m.real_mic()
            } else {
                m
            }
        })
        .collect();
    let spec = MeshSpec::new(Via::Quic, members, 10)
        .at(3_000, Action::Mute(0, true))
        .at(5_000, Action::Mute(0, false));
    let out = run_mesh(spec).await;
    let (late, reference) = (lateness(&out, 1, 0, 6_000), lateness(&out, 1, 2, 6_000));
    eprintln!("after the unmute: {late} ms; the reference at the same ear: {reference} ms");
    assert!(
        late <= reference + 70,
        "the unmuted voice is {late} ms late, the reference's {reference} ms"
    );
}

// ── The same, on the engine a group call runs with the flag off (`run_group_call`, v0.1.69's
// voice-only engine): it ticks throughout too, and read the microphone only while some leg's
// peer was in the room and we were not muted — trimming only on a pacer resync, which never
// comes here. Debug, QUIC, machine load 12-19 (2026-12-12): without the trim the
// starter's voice 205 ms against the reference's 105, and 224 after an unmute against 144;
// with it the starter 145 / a joiner 144 against 106 / 83, and 144 after an unmute against 105.

/// [`voice_is_not_held_back_by_what_the_microphone_queued_before_anyone_was_here`] with every
/// member on `run_group_call`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_flag_off_engine_does_not_hold_voice_back_by_what_the_microphone_queued_alone() {
    let _rig = riglock::take("group_share capture 0.1.69").await;
    let members = (0..3)
        .map(|i| {
            let m = MemberSpec::new(std::sync::Arc::new(Voice069), home(i, UP));
            match i {
                0 => m.real_mic(),
                1 => m.real_mic().joins_at(2_000),
                _ => m.joins_at(2_000),
            }
        })
        .collect();
    let out = run_mesh(MeshSpec::new(Via::Quic, members, 10)).await;
    let t0 = 5_000;
    for (who, late, reference) in [
        (
            "the starter",
            lateness(&out, 1, 0, t0),
            lateness(&out, 1, 2, t0),
        ),
        (
            "a joiner",
            lateness(&out, 0, 1, t0),
            lateness(&out, 0, 2, t0),
        ),
    ] {
        eprintln!("0.1.69 engine, {who}: {late} ms; the reference at the same ear: {reference} ms");
        assert!(
            late <= reference + 70,
            "{who}'s voice is {late} ms late, the reference's {reference} ms"
        );
    }
}

/// [`voice_after_an_unmute_is_not_held_back_by_what_the_microphone_queued_while_muted`] with
/// every member on `run_group_call`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_flag_off_engine_does_not_hold_voice_back_after_an_unmute() {
    let _rig = riglock::take("group_share capture mute 0.1.69").await;
    let members = (0..3)
        .map(|i| {
            let m = MemberSpec::new(std::sync::Arc::new(Voice069), home(i, UP));
            if i < 2 {
                m.real_mic()
            } else {
                m
            }
        })
        .collect();
    let spec = MeshSpec::new(Via::Quic, members, 10)
        .at(3_000, Action::Mute(0, true))
        .at(5_000, Action::Mute(0, false));
    let out = run_mesh(spec).await;
    let (late, reference) = (lateness(&out, 1, 0, 6_000), lateness(&out, 1, 2, 6_000));
    eprintln!("0.1.69 engine, after the unmute: {late} ms; the reference: {reference} ms");
    assert!(
        late <= reference + 70,
        "the unmuted voice is {late} ms late, the reference's {reference} ms"
    );
}
