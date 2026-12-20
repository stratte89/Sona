use super::*;
use crate::media::video;
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, QpRange, RateControlMode,
    UsageType,
};
use openh264::formats::YUVBuffer;
use openh264::OpenH264API;

/// Moving detail: blocks of texture sliding sideways, so P frames carry real residual
/// (and noise-free enough that OpenH264 will code it at any quantiser).
fn picture(w: usize, h: usize, t: usize) -> Vec<u8> {
    let mut i420 = vec![128u8; w * h * 3 / 2];
    for y in 0..h {
        for x in 0..w {
            let v = ((x + t * 5) / 6 * 37 + (y / 6) * 53 + (x ^ y) % 7) % 251;
            i420[y * w + x] = v as u8;
        }
    }
    i420
}

/// Access units from OpenH264 with the quantiser pinned to `qp`.
fn pinned(qp: u8, frames: usize) -> Vec<Vec<u8>> {
    let (w, h) = (320, 192);
    let cfg = EncoderConfig::new()
        .usage_type(UsageType::CameraVideoRealTime)
        .bitrate(BitRate::from_bps(500_000))
        .max_frame_rate(FrameRate::from_hz(20.0))
        .rate_control_mode(RateControlMode::Bitrate)
        .intra_frame_period(IntraFramePeriod::from_num_frames(0))
        .qp(QpRange::new(qp, qp))
        .skip_frames(false);
    let mut enc = Encoder::with_api_config(OpenH264API::from_source(), cfg).expect("encoder");
    (0..frames)
        .map(|t| {
            let yuv = YUVBuffer::from_vec(picture(w, h, t), w, h);
            enc.encode(&yuv).expect("encode").to_vec()
        })
        .collect()
}

#[test]
fn reads_the_quantiser_openh264_was_held_to() {
    for qp in [16u8, 18, 24, 30, 36, 42, 48, 51] {
        let mut reader = SliceQp::new();
        for (i, au) in pinned(qp, 8).iter().enumerate() {
            assert_eq!(reader.read(au), Some(qp), "QP {qp}, frame {i}");
        }
    }
}

/// The encoder a share actually runs, on moving content at a starved rate and a
/// generous one: every frame read, every value inside the range it is configured for.
#[test]
fn reads_every_frame_of_the_screen_encoder() {
    let (w, h) = (640, 360);
    let mut means = Vec::new();
    for bitrate in [80_000u32, 3_000_000] {
        let mut enc = video::Encoder::realtime(video::Content::Screen).expect("encoder");
        video::H264Encode::set_rate(&mut enc, bitrate, 20.0);
        let mut reader = SliceQp::new();
        let mut seen = Vec::new();
        for t in 0..30 {
            let frame = video::Frame {
                width: w,
                height: h,
                i420: picture(w, h, t),
            };
            let au = enc.encode(&frame).expect("encode");
            if au.is_empty() {
                continue;
            }
            let qp = reader.read(&au).expect("readable");
            assert!((18..=48).contains(&qp), "{bitrate}: frame {t} QP {qp}");
            seen.push(qp);
        }
        assert!(seen.len() >= 25, "{bitrate}: {} frames", seen.len());
        means.push(seen.iter().map(|&q| q as f64).sum::<f64>() / seen.len() as f64);
    }
    // The starved rate pushes the quantiser up, the generous one lets it fall: what is
    // read follows the rate controller.
    assert!(
        means[0] > means[1] + 8.0,
        "mean QP starved {:.1}, generous {:.1}",
        means[0],
        means[1]
    );
}

#[test]
fn a_slice_before_its_parameter_sets_is_not_guessed_at() {
    let aus = pinned(30, 3);
    // The second access unit alone: a P frame, no SPS or PPS with it.
    assert_eq!(SliceQp::new().read(&aus[1]), None);
    // A fresh reader that has seen the keyframe reads it.
    let mut reader = SliceQp::new();
    reader.read(&aus[0]);
    assert_eq!(reader.read(&aus[1]), Some(30));
}

/// Nothing anyone hands this makes it panic or loop: truncations of real access units at
/// every length, every single bit flipped, and noise.
#[test]
fn no_input_panics() {
    let aus = pinned(28, 3);
    for au in &aus {
        for len in 0..au.len().min(400) {
            let mut reader = SliceQp::new();
            reader.read(&aus[0][..len.min(aus[0].len())]);
            let _ = reader.read(&au[..len]);
        }
        for bit in 0..au.len().min(200) * 8 {
            let mut bent = au.clone();
            bent[bit / 8] ^= 0x80 >> (bit % 8);
            let mut reader = SliceQp::new();
            let _ = reader.read(&aus[0]);
            let _ = reader.read(&bent);
            let _ = SliceQp::new().read(&bent);
        }
    }
    let mut x = 0x2545_f491u32;
    for _ in 0..2_000 {
        let mut noise = vec![0u8; (x % 300) as usize];
        for b in noise.iter_mut() {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *b = x as u8;
        }
        // Start codes and parameter-set headers, so the noise reaches the parsers.
        for (i, head) in [[0, 0, 1, 0x67], [0, 0, 1, 0x68], [0, 0, 1, 0x65]]
            .iter()
            .enumerate()
        {
            let at = (i * noise.len() / 3).min(noise.len());
            noise.splice(at..at, head.iter().copied());
        }
        let _ = SliceQp::new().read(&noise);
    }
    // Long runs of zeros (an Exp-Golomb code that never ends) and of ones.
    let _ = SliceQp::new().read(&[[0u8, 0, 1, 0x67].as_slice(), &[0; 200]].concat());
    let _ = SliceQp::new().read(&[[0u8, 0, 1, 0x67].as_slice(), &[0xFF; 200]].concat());
}

// ── Streams written by hand, for what OpenH264's baseline output never contains ──

/// A bit writer for parameter sets and slice headers.
#[derive(Default)]
struct Writer(Vec<bool>);

impl Writer {
    fn u(mut self, n: u32, v: u64) -> Self {
        for i in (0..n).rev() {
            self.0.push((v >> i) & 1 == 1);
        }
        self
    }
    fn ue(self, v: u64) -> Self {
        let n = 64 - (v + 1).leading_zeros() - 1;
        self.u(n, 0).u(n + 1, v + 1)
    }
    fn se(self, v: i64) -> Self {
        let k = if v > 0 { 2 * v - 1 } else { -2 * v };
        self.ue(k as u64)
    }
    /// The NAL unit: header byte, the bits, stop bit, emulation prevention.
    fn nal(mut self, header: u8) -> Vec<u8> {
        self.0.push(true);
        while !self.0.len().is_multiple_of(8) {
            self.0.push(false);
        }
        let raw: Vec<u8> = self
            .0
            .chunks(8)
            .map(|c| c.iter().fold(0u8, |b, &bit| (b << 1) | bit as u8))
            .collect();
        let mut out = vec![0, 0, 0, 1, header];
        let mut zeros = 0;
        for byte in raw {
            if zeros >= 2 && byte <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            out.push(byte);
        }
        out
    }
}

/// What a stream's parameter sets say, for the hand-written ones.
#[derive(Clone, Copy)]
struct Stream {
    profile: u64,
    scaling: bool,
    poc_type: u64,
    always_zero: bool,
    frame_mbs_only: bool,
    cabac: bool,
    bottom: bool,
    groups: u64,
    weighted: bool,
    init_qp: i64,
    redundant: bool,
}

const PLAIN: Stream = Stream {
    profile: 66,
    scaling: false,
    poc_type: 0,
    always_zero: false,
    frame_mbs_only: true,
    cabac: false,
    bottom: false,
    groups: 0,
    weighted: false,
    init_qp: 0,
    redundant: false,
};

fn sps_nal(s: Stream) -> Vec<u8> {
    let mut w = Writer::default().u(8, s.profile).u(16, 40).ue(0);
    if s.profile == 100 {
        w = w.ue(1).ue(0).ue(0).u(1, 0).u(1, s.scaling as u64);
    }
    w = w.ue(4); // log2_max_frame_num 8
    w = w.ue(s.poc_type);
    match s.poc_type {
        0 => w = w.ue(2), // log2_max_poc_lsb 6
        1 => {
            w = w.u(1, s.always_zero as u64).se(-1).se(0).ue(2).se(2).se(-2);
        }
        _ => {}
    }
    w.ue(2)
        .u(1, 0)
        .ue(79)
        .ue(44)
        .u(1, s.frame_mbs_only as u64)
        .u(1, 1) // direct_8x8_inference
        .u(1, 0) // cropping
        .u(1, 0) // vui
        .nal(0x67)
}

fn pps_nal(s: Stream, id: u64) -> Vec<u8> {
    Writer::default()
        .ue(id)
        .ue(0)
        .u(1, s.cabac as u64)
        .u(1, s.bottom as u64)
        .ue(s.groups)
        .ue(0)
        .ue(0)
        .u(1, s.weighted as u64)
        .u(2, 0)
        .se(s.init_qp)
        .se(0)
        .se(0)
        .u(1, 1)
        .u(1, 0)
        .u(1, s.redundant as u64)
        .nal(0x68)
}

/// A slice header of `slice_type` (0 P, 1 B, 2 I) with every optional part the stream's
/// settings call for, ending in `slice_qp_delta`.
fn slice_nal(
    s: Stream,
    slice_type: u64,
    idr: bool,
    reference: bool,
    pps_id: u64,
    delta: i64,
) -> Vec<u8> {
    let mut w = Writer::default().ue(0).ue(slice_type).ue(pps_id).u(8, 5);
    if idr {
        w = w.ue(1);
    }
    match s.poc_type {
        0 => {
            w = w.u(6, 10);
            if s.bottom {
                w = w.se(-1);
            }
        }
        1 if !s.always_zero => {
            w = w.se(3);
            if s.bottom {
                w = w.se(1);
            }
        }
        _ => {}
    }
    if s.redundant {
        w = w.ue(0);
    }
    let (p, b) = (slice_type.is_multiple_of(5), slice_type % 5 == 1);
    if b {
        w = w.u(1, 1);
    }
    if p || b {
        w = w.u(1, 1).ue(1);
        if b {
            w = w.ue(0);
        }
    }
    if p || b {
        // Reorder: two operations then the end, on each list there is.
        for _ in 0..if b { 2 } else { 1 } {
            w = w.u(1, 1).ue(0).ue(3).ue(2).ue(1).ue(3);
        }
    }
    if reference {
        if idr {
            w = w.u(1, 0).u(1, 0);
        } else {
            // Adaptive marking: one of each operation, then the end.
            w = w
                .u(1, 1)
                .ue(1)
                .ue(4)
                .ue(2)
                .ue(1)
                .ue(3)
                .ue(2)
                .ue(0)
                .ue(4)
                .ue(2)
                .ue(5)
                .ue(6)
                .ue(1)
                .ue(0);
        }
    }
    if s.cabac && slice_type % 5 != 2 {
        w = w.ue(1);
    }
    let kind = if idr { 5 } else { 1 };
    w.se(delta)
        .u(5, 0b10110)
        .nal(((reference as u8) << 5) | kind)
}

fn read(s: Stream, slice: Vec<u8>) -> Option<u8> {
    let au = [sps_nal(s), pps_nal(s, 0), slice].concat();
    SliceQp::new().read(&au)
}

#[test]
fn follows_the_parts_of_a_slice_header_openh264_never_writes() {
    let cabac = Stream {
        cabac: true,
        ..PLAIN
    };
    let poc1 = Stream {
        poc_type: 1,
        bottom: true,
        ..PLAIN
    };
    let high = Stream {
        profile: 100,
        redundant: true,
        poc_type: 2,
        ..PLAIN
    };
    for (name, s) in [
        ("plain", PLAIN),
        ("cabac", cabac),
        ("poc 1", poc1),
        ("high", high),
    ] {
        for (slice_type, idr) in [
            (2, true),
            (7, true),
            (0, false),
            (5, false),
            (1, false),
            (6, false),
        ] {
            for reference in [true, false] {
                for (init, delta) in [(0, 0), (-8, 4), (10, 12), (-26, 0), (-26, 10), (25, 0)] {
                    let s = Stream { init_qp: init, ..s };
                    let want = (26 + init + delta) as u8;
                    let got = read(s, slice_nal(s, slice_type, idr, reference, 0, delta));
                    assert_eq!(
                        got,
                        Some(want),
                        "{name}, slice type {slice_type}, idr {idr}, ref {reference}, {init}/{delta}"
                    );
                }
            }
        }
    }
}

#[test]
fn what_it_does_not_follow_is_none() {
    let p = |s: Stream| read(s, slice_nal(s, 0, false, true, 0, 2));
    assert_eq!(p(PLAIN), Some(28), "the control case");
    assert_eq!(
        p(Stream {
            profile: 100,
            scaling: true,
            ..PLAIN
        }),
        None,
        "scaling matrices"
    );
    assert_eq!(
        p(Stream {
            frame_mbs_only: false,
            ..PLAIN
        }),
        None,
        "field coding"
    );
    assert_eq!(p(Stream { groups: 1, ..PLAIN }), None, "slice groups");
    assert_eq!(
        p(Stream {
            weighted: true,
            ..PLAIN
        }),
        None,
        "weighted prediction"
    );
    // A slice that names a picture parameter set that is not the one held.
    assert_eq!(read(PLAIN, slice_nal(PLAIN, 0, false, true, 3, 2)), None);
    // A quantiser outside 0..=51.
    assert_eq!(read(PLAIN, slice_nal(PLAIN, 0, false, true, 0, 30)), None);
    assert_eq!(read(PLAIN, slice_nal(PLAIN, 0, false, true, 0, -27)), None);
    // ... by as much as an Exp-Golomb code of 32 bits can say, either way, on top of the
    // largest and the smallest initial quantiser: no overflow, no panic, no answer.
    for init_qp in [25, -26] {
        let s = Stream { init_qp, ..PLAIN };
        for delta in [i32::MAX as i64, i32::MAX as i64 - 1, -(i32::MAX as i64)] {
            assert_eq!(
                read(s, slice_nal(s, 0, false, true, 0, delta)),
                None,
                "{init_qp}/{delta}"
            );
        }
    }
    // A picture parameter set whose initial quantiser is out of range.
    assert_eq!(
        p(Stream {
            init_qp: 26,
            ..PLAIN
        }),
        None
    );
    // No slice at all.
    assert_eq!(
        SliceQp::new().read(&[sps_nal(PLAIN), pps_nal(PLAIN, 0)].concat()),
        None
    );
}

#[test]
fn the_first_slice_is_the_one_read() {
    let au = [
        sps_nal(PLAIN),
        pps_nal(PLAIN, 0),
        slice_nal(PLAIN, 2, true, true, 0, -4),
        slice_nal(PLAIN, 2, true, true, 0, 9),
    ]
    .concat();
    assert_eq!(SliceQp::new().read(&au), Some(22));
}
