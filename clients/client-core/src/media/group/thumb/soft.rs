//! The software encoder for T frames: OpenH264, every frame an IDR with its parameter sets,
//! and its size held by the quantiser rather than by the encoder's rate control.
//!
//! The rate control does not hold a keyframe-only stream at a frame a second to its target:
//! measured on a busy 480×270 picture at 80 kbit/s, 82–118 kB a frame — eight to twelve
//! times the budget — frame after frame, the quantiser never raised. So the quantiser is
//! fixed per frame and chosen here: a frame over [`THUMB_CAP`] is made again coarser (by
//! about six per halving of its size, OpenH264's step), and the next frame starts from what
//! the last one needed — finer again when pictures come out well under [`THUMB_TARGET`].
//! An encoder is rebuilt for a new quantiser; at this size that costs about what one frame
//! does, once a second at most.

use openh264::encoder::{
    self, BitRate, Complexity, EncoderConfig, FrameRate, IntraFramePeriod, QpRange,
    RateControlMode, UsageType,
};
use openh264::formats::YUVBuffer;
use openh264::OpenH264API;

use super::{ThumbEncode, THUMB_BITRATE, THUMB_FPS};
use crate::media::video;

/// What a T frame aims at, bytes ([`THUMB_BITRATE`] at one a second) ...
pub const THUMB_TARGET: usize = (THUMB_BITRATE / 8) as usize;
/// ... and the most one may be (120 kbit/s at one a second): a frame over it is made again.
pub const THUMB_CAP: usize = 15_000;
/// The quantiser a share's first T frame is tried at, and the bounds it moves between.
const QP_FIRST: u8 = 34;
const QP_FINEST: u8 = 24;
const QP_COARSEST: u8 = 51;
/// Tries at one frame before the coarsest result is taken as it is.
const TRIES: usize = 3;

/// The software H.264 encoder (OpenH264) for the thumbnail layer. See the module docs.
pub struct SoftThumb {
    enc: Option<(encoder::Encoder, (usize, usize))>,
    qp: u8,
}

impl SoftThumb {
    pub fn open() -> Result<SoftThumb, String> {
        Ok(SoftThumb {
            enc: None,
            qp: QP_FIRST,
        })
    }

    /// The quantiser the next T frame starts from.
    pub fn qp(&self) -> u8 {
        self.qp
    }

    fn build(qp: u8) -> Result<encoder::Encoder, String> {
        let cfg = EncoderConfig::new()
            // (As the full stream's encoder, for the same reason: see `video::Encoder`.)
            .usage_type(UsageType::CameraVideoRealTime)
            .bitrate(BitRate::from_bps(THUMB_BITRATE))
            .max_frame_rate(FrameRate::from_hz(THUMB_FPS))
            .rate_control_mode(RateControlMode::Bitrate)
            .qp(QpRange::new(qp, qp))
            .intra_frame_period(IntraFramePeriod::from_num_frames(1))
            .complexity(Complexity::Low)
            // A small picture: one thread is quicker than the hand-over to several.
            .num_threads(1)
            .skip_frames(false)
            .scene_change_detect(false);
        encoder::Encoder::with_api_config(OpenH264API::from_source(), cfg)
            .map_err(|e| e.to_string())
    }

    fn once(&mut self, frame: &video::Frame) -> Result<Vec<u8>, String> {
        let dims = (frame.width, frame.height);
        let mut enc = match self.enc.take() {
            Some((enc, was)) if was == dims => enc,
            _ => Self::build(self.qp)?,
        };
        enc.force_intra_frame();
        let buf = YUVBuffer::from_vec(frame.i420.clone(), frame.width, frame.height);
        // (One that fails is dropped: a new one next time.)
        let au = enc.encode(&buf).map_err(|e| e.to_string())?.to_vec();
        self.enc = Some((enc, dims));
        Ok(au)
    }

    fn set_qp(&mut self, qp: u8) {
        let qp = qp.clamp(QP_FINEST, QP_COARSEST);
        if qp != self.qp {
            self.qp = qp;
            self.enc = None;
        }
    }
}

impl ThumbEncode for SoftThumb {
    fn encode_key(&mut self, frame: &video::Frame) -> Result<Vec<u8>, String> {
        if !frame.valid() {
            return Err("invalid frame".into());
        }
        let mut au = self.once(frame)?;
        for _ in 1..TRIES {
            if au.len() <= THUMB_CAP || self.qp >= QP_COARSEST {
                break;
            }
            // About six of the quantiser per halving of the size.
            let over = (au.len() as f64 / THUMB_TARGET as f64).log2();
            self.set_qp(self.qp.saturating_add((6.0 * over).ceil().max(2.0) as u8));
            au = self.once(frame)?;
        }
        // The next frame starts nearer the target.
        if au.len() > THUMB_TARGET {
            self.set_qp(self.qp + 1);
        } else if au.len() < THUMB_TARGET / 2 {
            self.set_qp(self.qp.saturating_sub(2));
        }
        Ok(au)
    }
}
