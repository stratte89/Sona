//! Scaling an I420 frame down, filtered: halved while it is still twice the size asked
//! for or more (each pixel the mean of a 2×2 block), then bilinear for the rest — steps 2
//! and 3 of the desktop shell's screen scaler, whose notes (`media_shell/pixels.rs`) say
//! why each step is the shape it is and what it was measured at.
//!
//! Here rather than in the shell because a group share makes its thumbnails from the
//! captured frame in the engine. The shell's display path, its preview and its screen
//! conversion use these same functions.

use super::video;

/// The size a `w`×`h` picture comes out at when `max_w` *wide* is asked for, whatever its
/// shape: the display path's cap on a peer's frame ([`scale_i420`]), which is a bound on
/// what that path has to move per row, not a screen's size.
pub fn width_scaled(w: usize, h: usize, max_w: usize) -> (usize, usize) {
    let ow = max_w.min(w) & !1;
    if ow == w & !1 {
        return (ow, h & !1);
    }
    (ow, (h * ow + w) / (2 * w) * 2)
}

/// An I420 frame at most `max_w` wide, filtered the same way (steps 2 and 3 of the shell's screen scaler);
/// the frame itself if it is no wider than that. (Wide, not its longer side: this is the
/// display path's cap — see [`width_scaled`].)
pub fn scale_i420(f: video::Frame, max_w: usize) -> video::Frame {
    let (ow, oh) = width_scaled(f.width, f.height, max_w);
    if ow >= f.width || ow < 16 || oh < 16 || !f.valid() {
        return f;
    }
    let (w, h) = (f.width, f.height);
    let (y, uv) = f.i420.split_at(w * h);
    let (u, v) = uv.split_at(w * h / 4);
    finish([y, u, v], (w, h), (ow, oh))
}

/// Steps 2 and 3: planes `pw`×`ph` (chroma half that each way) to an I420 frame
/// `ow`×`oh`.
pub fn finish(
    planes: [&[u8]; 3],
    (mut pw, mut ph): (usize, usize),
    (ow, oh): (usize, usize),
) -> video::Frame {
    let mut halved: Option<[Vec<u8>; 3]> = None;
    while pw >= 2 * ow {
        let (nw, nh) = ((pw / 2) & !1, (ph / 2) & !1);
        let [y, u, v] = halved
            .as_ref()
            .map_or(planes, |[y, u, v]| [&y[..], &u[..], &v[..]]);
        let next = [
            halve(y, pw, nw, nh),
            halve(u, pw / 2, nw / 2, nh / 2),
            halve(v, pw / 2, nw / 2, nh / 2),
        ];
        halved = Some(next);
        (pw, ph) = (nw, nh);
    }
    let [y, u, v] = halved
        .as_ref()
        .map_or(planes, |[y, u, v]| [&y[..], &u[..], &v[..]]);
    let mut i420 = vec![0u8; ow * oh * 3 / 2];
    let (yo, uv) = i420.split_at_mut(ow * oh);
    let (uo, vo) = uv.split_at_mut(ow * oh / 4);
    bilinear(y, pw, ph, yo, ow, oh);
    bilinear(u, pw / 2, ph / 2, uo, ow / 2, oh / 2);
    bilinear(v, pw / 2, ph / 2, vo, ow / 2, oh / 2);
    video::Frame {
        width: ow,
        height: oh,
        i420,
    }
}

/// The mean of each 2×2 block of two rows, into a row half as wide.
#[inline(always)]
pub fn mean2x2(a: &[u8], b: &[u8], out: &mut [u8]) {
    let (a, b) = (a.as_chunks::<2>().0, b.as_chunks::<2>().0);
    for ((p, q), o) in a.iter().zip(b).zip(out.iter_mut()) {
        *o = ((p[0] as u16 + p[1] as u16 + q[0] as u16 + q[1] as u16 + 2) >> 2) as u8;
    }
}

/// A plane `sw` wide at half its size (`nw`×`nh`, at most half of it each way), each
/// pixel the mean of a 2×2 block.
fn halve(src: &[u8], sw: usize, nw: usize, nh: usize) -> Vec<u8> {
    let mut out = vec![0u8; nw * nh];
    for (j, o) in out.chunks_exact_mut(nw).enumerate() {
        mean2x2(
            &src[2 * j * sw..][..2 * nw],
            &src[(2 * j + 1) * sw..][..2 * nw],
            o,
        );
    }
    out
}

/// Bilinear resampling of a plane, pixel centres aligned. For reductions of less than
/// two to one (see above); equal sizes are a copy.
fn bilinear(src: &[u8], sw: usize, sh: usize, dst: &mut [u8], dw: usize, dh: usize) {
    if (sw, sh) == (dw, dh) {
        dst.copy_from_slice(&src[..dw * dh]);
        return;
    }
    // Where output pixel `d` of `dn` falls on a source of `sn`, in 256ths of a pixel:
    // the source pixel at or before it, and the weight of the one after.
    let at = |d: usize, sn: usize, dn: usize| -> (usize, u32) {
        let pos = ((2 * d + 1) as u64 * sn as u64 * 128 / dn as u64) as usize;
        let pos = pos.saturating_sub(128).min((sn - 1) * 256);
        (pos >> 8, (pos & 255) as u32)
    };
    let (xs, fs): (Vec<usize>, Vec<u32>) = (0..dw).map(|x| at(x, sw, dw)).unzip();
    // A row blended vertically, 8 fractional bits, with one more pixel than the source
    // so that `x + 1` is always there (at the far edge its weight is 0).
    let mut mid = vec![0u16; sw + 1];
    for (y, out) in dst.chunks_exact_mut(dw).take(dh).enumerate() {
        let (y0, fy) = at(y, sh, dh);
        let a = &src[y0 * sw..][..sw];
        let b = &src[(y0 + 1).min(sh - 1) * sw..][..sw];
        let (wa, wb) = (256 - fy as u16, fy as u16);
        for ((m, &p), &q) in mid.iter_mut().zip(a).zip(b) {
            *m = p as u16 * wa + q as u16 * wb;
        }
        mid[sw] = mid[sw - 1];
        for ((o, &x), &f) in out.iter_mut().zip(&xs).zip(&fs) {
            let v = mid[x] as u32 * (256 - f) + mid[x + 1] as u32 * f;
            *o = ((v + 32768) >> 16) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: usize, h: usize) -> video::Frame {
        let mut i420 = vec![0u8; w * h * 3 / 2];
        for (i, b) in i420.iter_mut().enumerate() {
            *b = (i % 251) as u8; // non-power-of-two modulus: no accidental symmetry
        }
        video::Frame {
            width: w,
            height: h,
            i420,
        }
    }

    #[test]
    fn a_peer_frame_is_scaled_to_the_display_cap_not_halved() {
        let mut f = frame(1920, 1080);
        let s = scale_i420(f.clone(), 1280);
        assert_eq!((s.width, s.height), (1280, 720));
        assert!(s.valid());
        // Already small enough: the frame itself.
        let small = frame(1280, 720);
        let same = scale_i420(small.clone(), 1280);
        assert!(same.i420 == small.i420 && same.width == 1280);
        // Far over: halved first, then the rest.
        let big = frame(4096, 2160);
        let s = scale_i420(big, 1280);
        assert_eq!((s.width, s.height), (1280, 676));
        assert!(s.valid());
        // A flat picture stays flat.
        f.i420.fill(90);
        assert!(scale_i420(f, 1280).i420.iter().all(|&b| b == 90));
        // The cap is on the width: a portrait frame no wider than it is the frame itself.
        let tall = frame(1080, 1920);
        let same = scale_i420(tall.clone(), 1280);
        assert!(same.i420 == tall.i420 && (same.width, same.height) == (1080, 1920));
    }
}
