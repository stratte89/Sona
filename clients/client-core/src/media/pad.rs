//! Making a frame as large as the link is being asked to carry.
//!
//! The sender finds out what a link carries by sending it, a step at a time
//! ([`super::uplink`]): the next rung up is *tried*, and kept if the voice stays on time
//! while it is in use. But a screen that is not moving produces frames of a few hundred
//! bytes at any rung. Nothing is in use, the trial proves nothing — and so, without
//! this, was never made: a share of a page somebody is reading stayed at the size and
//! frame rate it opened at, on any link, and after a moment's trouble on the link stayed
//! where the trouble had left it until somebody scrolled for a quarter of a minute.
//!
//! So while a rung is on trial, each frame is brought up to what that rung would send
//! with bytes that mean nothing: an H.264 **filler data** NAL unit (type 12), which a
//! decoder is required to discard. The trial then tests the rung's rate whatever is on
//! the screen. It costs the link that rate for the second or two a trial lasts, and
//! nothing once the rung is taken or refused.
//!
//! Every byte after the start code is non-zero (`0x0c`, then `0xff`s, then the stop
//! bit), so no start code can appear inside it and no emulation prevention is needed.
//! Only ever sent to a peer that reports on video — a client that knows this — since
//! only for such a peer is anything ever on trial; all the same, the tests check it
//! against the real decoder, the one every released client has.

/// `start code || NAL header (nal_ref_idc 0, type 12)`.
const HEAD: [u8; 5] = [0, 0, 0, 1, 0x0c];

/// Bring an access unit up to `len` bytes, if it is short of that by enough to hold a
/// filler unit at all. One that is already that long is left alone.
pub(crate) fn pad(access_unit: &mut Vec<u8>, len: usize) {
    let short = len.saturating_sub(access_unit.len());
    // The header, one byte of filler, the stop bit.
    if short < HEAD.len() + 2 {
        return;
    }
    access_unit.reserve(short);
    access_unit.extend_from_slice(&HEAD);
    access_unit.resize(access_unit.len() + short - HEAD.len() - 1, 0xff);
    access_unit.push(0x80); // rbsp_trailing_bits
}

#[cfg(test)]
mod tests {
    use super::super::{stamp, video};
    use super::*;

    #[test]
    fn a_frame_is_brought_up_to_the_length_asked_and_never_past_it() {
        let frame = vec![0, 0, 0, 1, 0x65, 9, 9];
        for len in [0, 7, 8, 13, 14, 15, 100, 20_000] {
            let mut au = frame.clone();
            pad(&mut au, len);
            assert_eq!(&au[..frame.len()], &frame[..]);
            if len >= frame.len() + HEAD.len() + 2 {
                assert_eq!(au.len(), len);
                // Past its start code there is nothing a parser could take for another.
                assert!(au[frame.len() + 4..].iter().all(|b| *b != 0));
                assert_eq!(au.last(), Some(&0x80));
            } else {
                assert_eq!(au, frame, "padded by too little to be a unit ({len})");
            }
        }
    }

    /// What makes it safe to send: the decoder shows exactly the picture it would have
    /// shown without it — on keyframes and on the frames between them, stamped as every
    /// frame on the wire is.
    #[test]
    fn the_decoder_shows_the_same_picture_whatever_a_frame_was_padded_to() {
        let mut enc = video::Encoder::realtime(video::Content::Screen).unwrap();
        let mut plain = video::Decoder::new().unwrap();
        let mut padded = video::Decoder::new().unwrap();
        let (w, h) = (320usize, 240usize);
        let mut shown = 0;
        for i in 0..20u32 {
            let mut i420 = vec![128u8; w * h * 3 / 2];
            for y in 0..h {
                for x in 0..w {
                    i420[y * w + x] = ((x + y) as u32 + i * 9) as u8;
                }
            }
            let au = enc
                .encode(&video::Frame {
                    width: w,
                    height: h,
                    i420,
                })
                .unwrap();
            if au.is_empty() {
                continue;
            }
            let bare = stamp::attach(i * 50, &au);
            let mut with = bare.clone();
            pad(&mut with, bare.len() + 40 + i as usize * 997);
            assert!(with.len() > bare.len());
            assert_eq!(stamp::read(&with), Some(i * 50));
            let a = plain.decode(&bare).unwrap();
            let b = padded.decode(&with).unwrap();
            match (a, b) {
                (Some(a), Some(b)) => {
                    assert_eq!(a.i420, b.i420, "frame {i} decoded differently");
                    shown += 1;
                }
                (None, None) => {}
                _ => panic!("frame {i}: the padding changed whether a picture came out"),
            }
        }
        assert!(shown >= 15, "only {shown} frames decoded");
    }
}
