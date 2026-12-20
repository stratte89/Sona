//! What can be checked anywhere, and what needs the GPU.
//!
//! The ABI is not tested here at all — it is asserted in [`super::abi`], and those
//! assertions have already run by the time this file compiles. What is left to check is
//! the two things a compiler cannot: that a machine *without* NVENC takes the fallback
//! quietly, and that a machine *with* it produces a bitstream our own decoder accepts.

use client_core::media::video::{self, H264Encode};

use super::*;

/// A moving gradient. Flat grey compresses to nothing and would let an encoder that emits
/// almost no data pass; a per-frame phase shift also forces real inter prediction rather
/// than a run of skipped frames.
fn frame(w: usize, h: usize, phase: usize) -> video::Frame {
    let mut i420 = vec![128u8; w * h * 3 / 2];
    for y in 0..h {
        for x in 0..w {
            i420[y * w + x] = ((x * 7 + y * 3 + phase * 11) % 255) as u8;
        }
    }
    video::Frame {
        width: w,
        height: h,
        i420,
    }
}

/// The failure path every non-NVIDIA Linux machine takes. A `dlopen` of something that is
/// not installed has to be an ordinary `Err` — if it were anything else (a panic, an abort,
/// a link-time `NEEDED` entry) the app would not start on those machines at all, which is
/// the single thing this backend is not allowed to cost.
#[test]
fn a_library_that_is_not_there_is_just_an_error() {
    let e = api::load_for_test("libnvidia-encode-not-a-real-library.so.1")
        .err()
        .expect("a bogus soname must not load");
    assert!(e.contains("not present"), "unexpected error: {e}");
}

/// Opening on a machine with no NVENC must report *permanent*, not transient: there is no
/// point retrying a driver that is not installed, and `hwenc` needs that answer to write
/// the backend off instead of paying for a failed open on every frame.
#[test]
fn opening_without_a_driver_is_permanent() {
    if api::api().is_ok() {
        return; // this box has NVENC; the real test below covers it
    }
    match Encoder::open(video::Content::Screen) {
        Err(OpenFailure::Permanent(_)) => {}
        Err(OpenFailure::Transient(e)) => panic!("a missing driver is not transient: {e}"),
        Ok(_) => panic!("opened an encoder with no NVENC library"),
    }
}

/// The acceptance test: real frames through the GPU, and back out through the decoder the
/// peer will actually use.
///
/// Ignored because it needs an NVIDIA GPU with a free encode session:
/// `cargo test --lib -- --ignored nvenc`.
#[test]
#[ignore]
fn encodes_screen_frames_that_our_own_decoder_can_read() {
    const W: usize = 1280;
    const H: usize = 720;
    let mut enc = match Encoder::open(video::Content::Screen) {
        Ok(e) => e,
        Err(e) => panic!("NVENC did not open: {e}"),
    };
    let mut dec = video::Decoder::new().expect("decoder");

    enc.force_keyframe();
    let mut decoded = 0;
    let mut first: Option<Vec<u8>> = None;
    for i in 0..30 {
        let au = enc.encode(&frame(W, H, i)).expect("encode");
        if au.is_empty() {
            continue;
        }
        assert!(
            au.starts_with(&[0, 0, 0, 1]) || au.starts_with(&[0, 0, 1]),
            "frame {i} is not Annex-B"
        );
        if first.is_none() {
            first = Some(au.clone());
        }
        if let Some(out) = dec.decode(&au).expect("decode") {
            assert_eq!(
                (out.width, out.height),
                (W, H),
                "frame {i} decoded wrong size"
            );
            decoded += 1;
        }
    }
    assert!(decoded > 20, "only {decoded} of 30 frames decoded");

    // The first access unit has to stand alone, because that is the one a peer joining or
    // recovering starts from. A fresh decoder is the only honest way to ask.
    let mut cold = video::Decoder::new().expect("decoder");
    let out = cold
        .decode(&first.expect("at least one access unit"))
        .expect("cold decode")
        .expect("first access unit carried no keyframe");
    assert_eq!((out.width, out.height), (W, H));
}

/// The governor steps the shared screen down mid-call, which tears the session down and
/// builds a new one. The new stream has to be self-contained from its first frame —
/// remembering the *old* session's parameter sets and prepending them would hand the peer
/// an SPS that does not describe the picture that follows it.
#[test]
#[ignore]
fn a_resize_starts_a_stream_the_peer_can_join() {
    let mut enc = match Encoder::open(video::Content::Screen) {
        Ok(e) => e,
        Err(e) => panic!("NVENC did not open: {e}"),
    };
    let mut warm = video::Decoder::new().expect("decoder");
    for i in 0..5 {
        let au = enc.encode(&frame(1280, 720, i)).expect("encode");
        if !au.is_empty() {
            let _ = warm.decode(&au);
        }
    }
    // Half the width: what `SCREEN_WIDTHS` stepping down looks like to the encoder.
    let mut after = Vec::new();
    for i in 0..5 {
        let au = enc
            .encode(&frame(640, 360, i))
            .expect("encode after resize");
        if !au.is_empty() && after.is_empty() {
            after = au;
        }
    }
    let mut cold = video::Decoder::new().expect("decoder");
    let out = cold
        .decode(&after)
        .expect("cold decode after resize")
        .expect("first post-resize access unit carried no keyframe");
    assert_eq!((out.width, out.height), (640, 360));
}

/// Two encoders at once is the ordinary case — a call with the camera on and the screen
/// shared. It is also how the session limit gets hit, so the second one is required either
/// to work or to say `Transient`, never to write the backend off while the first is fine.
#[test]
#[ignore]
fn a_second_encoder_never_condemns_the_first() {
    let Ok(mut screen) = Encoder::open(video::Content::Screen) else {
        panic!("NVENC did not open");
    };
    match Encoder::open(video::Content::Camera) {
        Ok(mut camera) => {
            assert!(!camera
                .encode(&frame(640, 480, 0))
                .expect("camera")
                .is_empty());
            assert!(!screen
                .encode(&frame(1280, 720, 0))
                .expect("screen")
                .is_empty());
        }
        Err(OpenFailure::Transient(_)) => {
            // No session to spare. The first encoder must be untouched by that.
            assert!(!screen
                .encode(&frame(1280, 720, 0))
                .expect("screen")
                .is_empty());
        }
        Err(OpenFailure::Permanent(e)) => {
            panic!("a second session failing is not permanent: {e}")
        }
    }
}

/// Every size the screen scaler can hand the encoder, not only the halves of a monitor:
/// a fraction of 1080p (1440×810), an ultrawide at the top width (1920×804), a laptop
/// panel (1366×768, whose chroma rows are an odd 683 wide). 810 and 804 are not whole
/// macroblocks; the encoder pads to them and crops in the stream, and the picture has to
/// come back out of a cold decoder at the size it went in.
#[test]
#[ignore]
fn encodes_every_size_the_screen_scaler_makes() {
    let mut enc = match Encoder::open(video::Content::Screen) {
        Ok(e) => e,
        Err(e) => panic!("NVENC did not open: {e}"),
    };
    for (w, h) in [
        (1440, 810),
        (1920, 804),
        (1366, 768),
        (1280, 720),
        (1000, 600),
        (960, 540),
        (1920, 1080),
    ] {
        let mut first = Vec::new();
        let mut warm = video::Decoder::new().expect("decoder");
        let mut decoded = 0;
        for i in 0..6 {
            let au = enc.encode(&frame(w, h, i)).expect("encode");
            if au.is_empty() {
                continue;
            }
            if first.is_empty() {
                first = au.clone();
            }
            if let Some(out) = warm.decode(&au).expect("decode") {
                assert_eq!((out.width, out.height), (w, h));
                decoded += 1;
            }
        }
        assert!(decoded >= 4, "{w}x{h}: {decoded} of 6 decoded");
        let mut cold = video::Decoder::new().expect("decoder");
        let out = cold
            .decode(&first)
            .expect("cold decode")
            .expect("first access unit carried no keyframe");
        assert_eq!((out.width, out.height), (w, h), "{w}x{h} came back wrong");
    }
}

/// The screen's size follows its encoder's quantiser, read out of the bitstream
/// (`client_core::media::qp`) rather than asked of each backend. NVENC writes Main
/// profile — CABAC, which OpenH264 never does — and every frame of it has to be readable,
/// and follow the rate: a starved rate coded coarser than a generous one.
#[test]
#[ignore]
fn the_quantiser_can_be_read_from_what_nvenc_writes() {
    use client_core::media::qp::SliceQp;
    let mut means = Vec::new();
    for bitrate in [150_000u32, 6_000_000] {
        let mut enc = match Encoder::open(video::Content::Screen) {
            Ok(e) => e,
            Err(e) => panic!("NVENC did not open: {e}"),
        };
        enc.set_rate(bitrate, 20.0);
        let mut reader = SliceQp::new();
        let mut qps = Vec::new();
        for i in 0..40 {
            let au = enc.encode(&frame(1280, 720, i)).expect("encode");
            if au.is_empty() {
                continue;
            }
            let qp = reader.read(&au);
            assert!(qp.is_some(), "{bitrate}: frame {i} unreadable");
            qps.push(qp.unwrap_or_default() as f64);
        }
        assert!(qps.len() >= 30, "{bitrate}: {} frames", qps.len());
        eprintln!("NVENC at {bitrate} bit/s: QP {qps:?}");
        means.push(qps[5..].iter().sum::<f64>() / (qps.len() - 5) as f64);
    }
    assert!(
        means[0] > means[1] + 6.0,
        "mean QP {:.1} starved, {:.1} generous",
        means[0],
        means[1]
    );
}

/// Every rung of the screen's ladder through one encoder, the way the engine moves it
/// (`set_rate`, which reopens the session) — up to the two at thirty frames a second and
/// back down. Each reopen has to go on decoding in the decoder the peer already has, and
/// each rung's frames have to stay inside what its bitrate and frame rate give a frame:
/// the VBV is one frame (see `initialize`), and a frame over it is a burst the pacing has
/// to absorb.
#[test]
#[ignore]
fn follows_every_rung_of_the_screen_ladder_and_back() {
    let ladder = client_core::media::uplink::SCREEN_LADDER;
    let mut enc = match Encoder::open(video::Content::Screen) {
        Ok(e) => e,
        Err(e) => panic!("NVENC did not open: {e}"),
    };
    let mut dec = video::Decoder::new().expect("decoder");
    let mut phase = 0;
    for rung in ladder.iter().rev().chain(ladder.iter()) {
        enc.set_rate(rung.bitrate, rung.fps);
        let budget = rung.bitrate as f64 / rung.fps as f64 / 8.0;
        let (mut sizes, mut spent) = (Vec::new(), std::time::Duration::ZERO);
        for _ in 0..30 {
            let started = std::time::Instant::now();
            let au = enc.encode(&frame(1920, 1080, phase)).expect("encode");
            spent += started.elapsed();
            phase += 1;
            if au.is_empty() {
                continue;
            }
            dec.decode(&au).expect("decode after a change of rate");
            sizes.push(au.len());
        }
        // The first is the reopen's keyframe, coded to its own rules.
        let steady = &sizes[1..];
        let largest = steady.iter().copied().max().unwrap_or(0) as f64;
        let mean = steady.iter().sum::<usize>() as f64 / steady.len().max(1) as f64;
        eprintln!(
            "NVENC {} kbit/s @ {} fps: {} frames, mean {:.1} kB, largest {:.1} kB of a {:.1} kB \
             budget, keyframe {:.1} kB, {:.2} ms a frame",
            rung.bitrate / 1000,
            rung.fps,
            sizes.len(),
            mean / 1000.0,
            largest / 1000.0,
            budget / 1000.0,
            sizes.first().copied().unwrap_or(0) as f64 / 1000.0,
            spent.as_secs_f64() * 1000.0 / 30.0
        );
        assert!(sizes.len() >= 28, "{rung:?}: {} of 30 frames", sizes.len());
        // Held to it where the rate is the relay's business: the 3 Mb/s rung and the two
        // above, whose sum with the voice has to stay under a member's byte budget there.
        // (Below, a picture this size has a floor of its own under a starved rate.)
        if rung.bitrate >= client_core::media::uplink::SCREEN_UNSTEERED.bitrate {
            assert!(
                largest <= budget * 1.5,
                "{rung:?}: a {largest:.0}-byte frame against a {budget:.0}-byte budget"
            );
        }
    }
}
