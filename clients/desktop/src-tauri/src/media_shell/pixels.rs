//! Packed-pixel → planar I420 conversion, and the scaling every capture path uses to
//! keep frames inside the encoder's budget. Pure arithmetic over buffers: no platform
//! APIs, which is what makes it the part of the capture stack that unit tests can
//! actually reach.

use client_core::media::video;
// The filtered scaler's last two steps, shared with client-core (a group share scales its
// thumbnails with them): see `client_core::media::scale`.
pub(super) use client_core::media::scale::scale_i420;
use client_core::media::scale::{finish, mean2x2, width_scaled};

/// Convert packed RGB-ish pixels to planar I420 with optional integer decimation.
/// `ro/go/bo` are the channel offsets inside one `step`-byte pixel (so RGB, RGBA and
/// BGRX all funnel through here). Nearest-neighbour decimation: cheap, and for screen
/// content it keeps text edges crisper than a box filter at the same cost.
pub(crate) fn packed_to_i420(
    data: &[u8],
    w: usize,
    h: usize,
    step: usize,
    (ro, go, bo): (usize, usize, usize),
    decim: usize,
) -> Option<video::Frame> {
    if decim == 0 || w < 16 * decim || h < 16 * decim || data.len() < w * h * step {
        return None;
    }
    let ow = (w / decim) & !1;
    let oh = (h / decim) & !1;
    let mut i420 = vec![0u8; ow * oh * 3 / 2];
    let (ypl, uv) = i420.split_at_mut(ow * oh);
    let (upl, vpl) = uv.split_at_mut(ow * oh / 4);
    // Row slices, and chroma only on even rows. A 4K screen grab is ~8 M output pixels
    // a frame; indexing the whole buffer per component (and re-testing the chroma
    // condition per pixel) is the difference between keeping the frame rate and not.
    for oy in 0..oh {
        let src = &data[(oy * decim) * w * step..(oy * decim + 1) * w * step];
        let ydst = &mut ypl[oy * ow..(oy + 1) * ow];
        let luma = |r: i32, g: i32, b: i32| {
            (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8
        };
        if oy % 2 == 0 {
            let crow = (oy / 2) * (ow / 2);
            for (ox, y) in ydst.iter_mut().enumerate() {
                let p = ox * decim * step;
                let (r, g, b) = (src[p + ro] as i32, src[p + go] as i32, src[p + bo] as i32);
                *y = luma(r, g, b);
                if ox % 2 == 0 {
                    let c = crow + ox / 2;
                    upl[c] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                    vpl[c] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                }
            }
        } else {
            for (ox, y) in ydst.iter_mut().enumerate() {
                let p = ox * decim * step;
                *y = luma(src[p + ro] as i32, src[p + go] as i32, src[p + bo] as i32);
            }
        }
    }
    Some(video::Frame {
        width: ow,
        height: oh,
        i420,
    })
}

// ── Screen frames at the width the encoder asks for ─────────────────────────────────
//
// The screen used to be shrunk the same way as the camera: by a whole factor, keeping
// every second (third, ...) pixel of every second row. A 1920-wide screen therefore
// came in exactly two sizes, 1920 and 960 — asked for 1440 or 1280 it got 960 — and a
// 2560-wide one got 1280 even at the top of the ladder, where 1920 was asked for. And
// what it got was aliased: a pixel kept, its neighbour dropped, so a line of text one
// pixel high is there or not depending on which row it fell on.
//
// What is done instead is what any scaler does, in three steps, chosen so that each is
// cheap and none aliases:
//
// 1. Packed → planar, at the source's size or — when the reduction is two to one or
//    more — at half of it, each pixel the mean of a 2×2 block. Chroma is the mean of
//    the block of source pixels each sample covers.
// 2. While what is left is still twice the size or more: halved again, the same way.
//    (Only for sources over twice the width asked for: 4K and up.)
// 3. Bilinear for the rest — a reduction of less than two to one, where a two-tap
//    filter already gives every source pixel a share of some output pixel, and the
//    result matches a true area filter (measured with swscale on game footage, within
//    noise). A plain two-tap filter asked for four to one would read one source pixel
//    in four and alias like the decimation it replaces; that is what the first two
//    steps are for.
//
// Measured on a Ryzen 5 3600, release, one thread, 1920×1080 BGRX: to 1440×810 in
// about the time the 1:1 conversion takes (4.3 ms against 4.2), and against
// `ffmpeg -vf scale=…:flags=fast_bilinear` on the same frames, equal or better: +0.2 dB
// PSNR at 1440 wide, +0.9 at 1280, +2 at 960 (where swscale's "fast" bilinear samples
// rather than averages). A source at or under the width asked for goes through the
// conversion above exactly as before: same code, same bytes.

/// Byte order of a 4-byte packed pixel, as the capture APIs hand them over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Order {
    /// B, G, R, X: X11 `ZPixmap` at depth 24 on a little-endian machine.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Bgrx,
    /// R, G, B, A: `xcap` on Windows and macOS, Android's `ImageReader`.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Rgbx,
}

impl Order {
    fn offsets(self) -> (usize, usize, usize) {
        match self {
            Order::Bgrx => (2, 1, 0),
            Order::Rgbx => (0, 1, 2),
        }
    }
}

/// The size a `w`×`h` screen comes out at when `max` is asked for: its *longer* side at
/// most that, never larger than it is, its own aspect to the nearest even line, both
/// sides even. 2560×1440 asked for 1920 is 1920×1080; 3440×1440 is 1920×804; 1920×1080
/// asked for 1440 is 1440×810 — and a portrait 1080×1920 asked for 960 is 540×960, as a
/// landscape one is 960×540: every rung's width was set for a landscape picture, and
/// bounding only the width let a portrait one through at three times the pixels.
pub(crate) fn scaled_size(w: usize, h: usize, max: usize) -> (usize, usize) {
    if h > w {
        let (oh, ow) = width_scaled(h, w, max);
        return (ow, oh);
    }
    width_scaled(w, h, max)
}

/// A screen grab of 4-byte pixels to I420, its longer side at most `max` (see
/// [`scaled_size`]), filtered. `None` for a buffer too short for `w`×`h` or a result
/// under 16 pixels on either side (which the encoder would refuse).
pub(crate) fn screen_to_i420(
    data: &[u8],
    w: usize,
    h: usize,
    order: Order,
    max: usize,
) -> Option<video::Frame> {
    let (ow, oh) = scaled_size(w, h, max);
    if ow == w & !1 {
        // Nothing to scale: the conversion every frame of this size has always had.
        return packed_to_i420(data, w, h, 4, order.offsets(), 1);
    }
    if ow < 16 || oh < 16 || data.len() < w * h * 4 {
        return None;
    }
    // Step 1. (The working planes are kept between frames: this runs on one capture
    // thread at the frame rate, and a fresh 2–8 MB a frame is measurably slower.)
    let half = w >= 2 * ow;
    let (pw, ph) = if half {
        ((w / 2) & !1, (h / 2) & !1)
    } else {
        (w & !1, h & !1)
    };
    let (mut y, mut u, mut v) = WORK.with(|work| work.take());
    y.resize(pw * ph, 0);
    u.resize(pw * ph / 4, 0);
    v.resize(pw * ph / 4, 0);
    let planes = (&mut y[..], &mut u[..], &mut v[..]);
    match (order, half) {
        (Order::Bgrx, false) => planar::<2, 1, 0>(data, w, pw, ph, planes),
        (Order::Rgbx, false) => planar::<0, 1, 2>(data, w, pw, ph, planes),
        (Order::Bgrx, true) => planar_half::<2, 1, 0>(data, w, pw, ph, planes),
        (Order::Rgbx, true) => planar_half::<0, 1, 2>(data, w, pw, ph, planes),
    }
    let frame = finish([&y, &u, &v], (pw, ph), (ow, oh));
    WORK.with(|work| work.set((y, u, v)));
    Some(frame)
}

thread_local! {
    /// [`screen_to_i420`]'s working planes, kept for the next frame.
    static WORK: std::cell::Cell<(Vec<u8>, Vec<u8>, Vec<u8>)> =
        const { std::cell::Cell::new((Vec::new(), Vec::new(), Vec::new())) };
}

/// The same luma as [`packed_to_i420`], in 16-bit arithmetic: at most 220 × 255 + 128,
/// which fits, and lets the compiler do several pixels at a time.
#[inline(always)]
fn luma16(r: i16, g: i16, b: i16) -> u8 {
    ((66 * r as u16 + 129 * g as u16 + 25 * b as u16 + 128) >> 8) as u8 + 16
}

/// The same chroma as [`packed_to_i420`]: each sum within ±112 × 255 + 128, which fits
/// 16 bits.
#[inline(always)]
fn chroma16(r: i16, g: i16, b: i16) -> (u8, u8) {
    (
        (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128) as u8,
        (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128) as u8,
    )
}

type Planes<'a> = (&'a mut [u8], &'a mut [u8], &'a mut [u8]);

/// Packed → planar at the source's own resolution (the first `pw`×`ph` of it), chroma
/// the mean of each 2×2 block. `RO`/`GO`/`BO`: the channels' offsets in a pixel.
fn planar<const RO: usize, const GO: usize, const BO: usize>(
    data: &[u8],
    w: usize,
    pw: usize,
    ph: usize,
    (y, u, v): Planes,
) {
    // Full-resolution chroma for the two rows of a pair, before it is averaged.
    let mut rows = [vec![0u8; pw], vec![0u8; pw], vec![0u8; pw], vec![0u8; pw]];
    let [ua, va, ub, vb] = &mut rows;
    let pairs = y
        .chunks_exact_mut(2 * pw)
        .zip(u.chunks_exact_mut(pw / 2).zip(v.chunks_exact_mut(pw / 2)));
    for (j, (yy, (uo, vo))) in pairs.take(ph / 2).enumerate() {
        let (ya, yb) = yy.split_at_mut(pw);
        let both = [
            (2 * j, (&mut *ya, &mut *ua, &mut *va)),
            (2 * j + 1, (&mut *yb, &mut *ub, &mut *vb)),
        ];
        for (row, (yr, ur, vr)) in both {
            let src = data[row * w * 4..][..pw * 4].as_chunks::<4>().0;
            for (((p, y), u), v) in src
                .iter()
                .zip(yr.iter_mut())
                .zip(ur.iter_mut())
                .zip(vr.iter_mut())
            {
                let (r, g, b) = (p[RO] as i16, p[GO] as i16, p[BO] as i16);
                *y = luma16(r, g, b);
                (*u, *v) = chroma16(r, g, b);
            }
        }
        mean2x2(ua, ub, uo);
        mean2x2(va, vb, vo);
    }
}

/// Packed → planar at half the source's resolution (`pw`×`ph`): each pixel the mean of
/// a 2×2 block of the source, each chroma sample of a 4×4 one.
fn planar_half<const RO: usize, const GO: usize, const BO: usize>(
    data: &[u8],
    w: usize,
    pw: usize,
    ph: usize,
    (y, u, v): Planes,
) {
    let mut sums = [vec![0u16; pw], vec![0u16; pw], vec![0u16; pw]];
    let mut rows = [vec![0u8; pw], vec![0u8; pw], vec![0u8; pw], vec![0u8; pw]];
    let [ua, va, ub, vb] = &mut rows;
    let pairs = y
        .chunks_exact_mut(2 * pw)
        .zip(u.chunks_exact_mut(pw / 2).zip(v.chunks_exact_mut(pw / 2)));
    for (j, (yy, (uo, vo))) in pairs.take(ph / 2).enumerate() {
        let (ya, yb) = yy.split_at_mut(pw);
        let both = [
            (4 * j, (&mut *ya, &mut *ua, &mut *va)),
            (4 * j + 2, (&mut *yb, &mut *ub, &mut *vb)),
        ];
        for (row, (yr, ur, vr)) in both {
            let [rs, gs, bs] = &mut sums;
            let (s0, s1) = (
                data[row * w * 4..][..pw * 8].as_chunks::<8>().0,
                data[(row + 1) * w * 4..][..pw * 8].as_chunks::<8>().0,
            );
            for ((((p, q), r), g), b) in s0
                .iter()
                .zip(s1)
                .zip(rs.iter_mut())
                .zip(gs.iter_mut())
                .zip(bs.iter_mut())
            {
                let sum = |c: usize| p[c] as u16 + p[c + 4] as u16 + q[c] as u16 + q[c + 4] as u16;
                (*r, *g, *b) = (sum(RO), sum(GO), sum(BO));
            }
            let means = rs.iter().zip(gs.iter()).zip(bs.iter());
            for ((((r, g), b), y), (u, v)) in means
                .zip(yr.iter_mut())
                .zip(ur.iter_mut().zip(vr.iter_mut()))
            {
                let mean = |s: u16| ((s + 2) >> 2) as i16;
                let (r, g, b) = (mean(*r), mean(*g), mean(*b));
                *y = luma16(r, g, b);
                (*u, *v) = chroma16(r, g, b);
            }
        }
        mean2x2(ua, ub, uo);
        mean2x2(va, vb, vo);
    }
}

/// Rotate a tight I420 frame clockwise by 0/90/180/270 degrees. Android camera sensors
/// are landscape-mounted; the Kotlin bridge passes the rotation that makes the frame
/// upright (see `nativeVideoFrame`). Unused on desktop builds (cameras arrive upright).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn rotate_i420(frame: video::Frame, deg: u32) -> video::Frame {
    if deg == 0 || !frame.valid() {
        return frame;
    }
    let (w, h) = (frame.width, frame.height);
    fn rot_plane(src: &[u8], w: usize, h: usize, deg: u32, dst: &mut Vec<u8>) {
        match deg {
            90 => {
                // dst is h×w; dst[r][c] = src[h-1-c][r]
                for r in 0..w {
                    for c in 0..h {
                        dst.push(src[(h - 1 - c) * w + r]);
                    }
                }
            }
            180 => dst.extend(src[..w * h].iter().rev()),
            270 => {
                // dst is h×w; dst[r][c] = src[c][w-1-r]
                for r in 0..w {
                    for c in 0..h {
                        dst.push(src[c * w + (w - 1 - r)]);
                    }
                }
            }
            _ => dst.extend_from_slice(&src[..w * h]),
        }
    }
    let (cw, ch) = (w / 2, h / 2);
    let ysz = w * h;
    let csz = cw * ch;
    let mut out = Vec::with_capacity(frame.i420.len());
    rot_plane(&frame.i420[..ysz], w, h, deg, &mut out);
    rot_plane(&frame.i420[ysz..ysz + csz], cw, ch, deg, &mut out);
    rot_plane(&frame.i420[ysz + csz..ysz + 2 * csz], cw, ch, deg, &mut out);
    let (ow, oh) = if deg == 180 { (w, h) } else { (h, w) };
    video::Frame {
        width: ow,
        height: oh,
        i420: out,
    }
}

/// Decimation factor that brings `w` at or under `max_w`.
pub(crate) fn decim_for(w: usize, max_w: usize) -> usize {
    let mut d = 1;
    while w / d > max_w {
        d += 1;
    }
    d
}

/// Nearest-neighbour decimation of an I420 frame, used for the self-view thumbnail
/// (shipping the full capture resolution over IPC would be wasted bandwidth).
pub(super) fn shrink_i420(f: &video::Frame, max_w: usize) -> video::Frame {
    let d = decim_for(f.width, max_w);
    if d <= 1 {
        return f.clone();
    }
    let (w, h) = (f.width, f.height);
    let ow = (w / d) & !1;
    let oh = (h / d) & !1;
    let mut out = vec![0u8; ow * oh * 3 / 2];
    let (y_src, uv_src) = f.i420.split_at(w * h);
    let (u_src, v_src) = uv_src.split_at(w * h / 4);
    let (y_dst, uv_dst) = out.split_at_mut(ow * oh);
    let (u_dst, v_dst) = uv_dst.split_at_mut(ow * oh / 4);
    for oy in 0..oh {
        for ox in 0..ow {
            y_dst[oy * ow + ox] = y_src[oy * d * w + ox * d];
        }
    }
    let (cw, ch) = (w / 2, h / 2);
    let (ocw, och) = (ow / 2, oh / 2);
    for oy in 0..och {
        let sy = (oy * d).min(ch - 1);
        for ox in 0..ocw {
            let sx = (ox * d).min(cw - 1);
            u_dst[oy * ocw + ox] = u_src[sy * cw + sx];
            v_dst[oy * ocw + ox] = v_src[sy * cw + sx];
        }
    }
    video::Frame {
        width: ow,
        height: oh,
        i420: out,
    }
}

#[cfg(test)]
mod tests;
