use opusic_sys as ffi;

use super::EXPECT_PACKET_LOSS;

pub struct Encoder {
    ptr: *mut ffi::OpusEncoder,
    channels: i32,
}
// libopus states are plain heap structs; they are safe to move across threads as
// long as they are used from one thread at a time (&mut enforces that).
unsafe impl Send for Encoder {}

impl Encoder {
    /// Mono VoIP encoder at `rate` Hz, CBR at `bitrate` b/s, with **in-band FEC**.
    ///
    /// Opus' LBRR embeds a low-bitrate copy of the *previous* frame inside the
    /// current packet, so a receiver holding packet N+1 can rebuild a lost N (see
    /// [`Decoder::decode_fec`]). It is the single most effective thing available
    /// against ordinary packet loss on a voice call, and it is why every other
    /// softphone survives a 5 % link that this one chopped on.
    ///
    /// It was off, on the reasoning that "frames are CBR, losses play as silence".
    /// That is a non-sequitur twice over: CBR does not preclude FEC — LBRR is
    /// allocated *within* the constant bit budget, not on top of it — and "losses play
    /// as silence" describes the symptom being complained about, not a design.
    ///
    /// Costs nothing on the wire either way: the plaintext is padded to a constant
    /// [`PADDED_PLAINTEXT`] before sealing, so the frame is the same size whatever the
    /// codec puts in it.
    pub fn voip_mono_cbr(rate: u32, bitrate: i32) -> Result<Encoder, String> {
        let enc = Self::cbr(rate, 1, ffi::OPUS_APPLICATION_VOIP, bitrate)?;
        unsafe {
            if ffi::opus_encoder_ctl(enc.ptr, ffi::OPUS_SET_INBAND_FEC_REQUEST, 1i32)
                != ffi::OPUS_OK
            {
                return Err("opus set inband fec".into());
            }
            // The encoder only spends bits on LBRR in proportion to the loss it is
            // told to expect; left at the default zero, `OPUS_SET_INBAND_FEC` is
            // enabled and does nothing at all.
            if ffi::opus_encoder_ctl(
                enc.ptr,
                ffi::OPUS_SET_PACKET_LOSS_PERC_REQUEST,
                EXPECT_PACKET_LOSS,
            ) != ffi::OPUS_OK
            {
                return Err("opus set packet loss".into());
            }
        }
        Ok(enc)
    }

    /// Stereo general-audio encoder (screen-share sound: music survives, speech too),
    /// CBR for the same reason as voice: frame sizes must not track content.
    pub fn audio_stereo_cbr(rate: u32, bitrate: i32) -> Result<Encoder, String> {
        Self::cbr(rate, 2, ffi::OPUS_APPLICATION_AUDIO, bitrate)
    }

    fn cbr(rate: u32, channels: i32, application: i32, bitrate: i32) -> Result<Encoder, String> {
        let mut err = 0i32;
        let p = unsafe { ffi::opus_encoder_create(rate as i32, channels, application, &mut err) };
        if err != ffi::OPUS_OK || p.is_null() {
            return Err(format!("opus encoder create: {err}"));
        }
        let enc = Encoder { ptr: p, channels };
        unsafe {
            if ffi::opus_encoder_ctl(enc.ptr, ffi::OPUS_SET_BITRATE_REQUEST, bitrate)
                != ffi::OPUS_OK
            {
                return Err("opus set bitrate".into());
            }
            // CBR: frame sizes must not track speech content.
            if ffi::opus_encoder_ctl(enc.ptr, ffi::OPUS_SET_VBR_REQUEST, 0i32) != ffi::OPUS_OK {
                return Err("opus set cbr".into());
            }
        }
        Ok(enc)
    }

    /// Encode exactly one frame of PCM (interleaved when stereo); returns bytes written.
    pub fn encode(&mut self, pcm: &[i16], out: &mut [u8]) -> Result<usize, String> {
        let n = unsafe {
            ffi::opus_encode(
                self.ptr,
                pcm.as_ptr(),
                (pcm.len() / self.channels as usize) as i32, // frame size is per channel
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        if n < 0 {
            return Err(format!("opus encode: {n}"));
        }
        Ok(n as usize)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { ffi::opus_encoder_destroy(self.ptr) }
    }
}

pub struct Decoder {
    ptr: *mut ffi::OpusDecoder,
    channels: i32,
}
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn mono(rate: u32) -> Result<Decoder, String> {
        Self::new(rate, 1)
    }

    pub fn stereo(rate: u32) -> Result<Decoder, String> {
        Self::new(rate, 2)
    }

    fn new(rate: u32, channels: i32) -> Result<Decoder, String> {
        let mut err = 0i32;
        let p = unsafe { ffi::opus_decoder_create(rate as i32, channels, &mut err) };
        if err != ffi::OPUS_OK || p.is_null() {
            return Err(format!("opus decoder create: {err}"));
        }
        Ok(Decoder { ptr: p, channels })
    }

    /// Decode one packet into `pcm` (interleaved when stereo); returns samples
    /// written *per channel*.
    pub fn decode(&mut self, packet: &[u8], pcm: &mut [i16]) -> Result<usize, String> {
        let n = unsafe {
            ffi::opus_decode(
                self.ptr,
                packet.as_ptr(),
                packet.len() as i32,
                pcm.as_mut_ptr(),
                (pcm.len() / self.channels as usize) as i32,
                0,
            )
        };
        if n < 0 {
            return Err(format!("opus decode: {n}"));
        }
        Ok(n as usize)
    }

    /// Rebuild the frame *before* `packet` from the FEC copy carried inside it.
    ///
    /// The other half of [`Encoder::voip_mono_cbr`]'s in-band FEC. When sequence
    /// numbers show exactly one frame missing and the frame after it is in hand, this
    /// recovers the gap at a quality far above concealment — actual audio the peer
    /// spoke, at a lower bitrate, rather than an extrapolation of the last one.
    ///
    /// Only ever one frame: LBRR carries the immediately preceding frame and nothing
    /// further back. A packet with no FEC data in it (a peer that has FEC off, or a
    /// stretch the encoder judged not worth protecting) is not an error — libopus
    /// falls back to concealment and reports the same length, which is exactly what
    /// the caller wanted anyway.
    pub fn decode_fec(&mut self, packet: &[u8], pcm: &mut [i16]) -> Result<usize, String> {
        let n = unsafe {
            ffi::opus_decode(
                self.ptr,
                packet.as_ptr(),
                packet.len() as i32,
                pcm.as_mut_ptr(),
                (pcm.len() / self.channels as usize) as i32,
                1, // decode_fec
            )
        };
        if n < 0 {
            return Err(format!("opus decode fec: {n}"));
        }
        Ok(n as usize)
    }

    /// Conceal one lost 20 ms frame: libopus extrapolates from decoder state
    /// (`opus_decode` with a NULL packet) instead of handing playout a hole.
    ///
    /// A gap filled with digital silence is a click at each edge, and a jittery
    /// link is nothing but such gaps — the difference between "choppy" and "a
    /// slightly soft syllable". The run is capped by the caller; libopus fades its
    /// own extrapolation out over a few frames anyway.
    pub fn conceal(&mut self, pcm: &mut [i16]) -> Result<usize, String> {
        let n = unsafe {
            ffi::opus_decode(
                self.ptr,
                std::ptr::null(),
                0,
                pcm.as_mut_ptr(),
                (pcm.len() / self.channels as usize) as i32,
                0,
            )
        };
        if n < 0 {
            return Err(format!("opus conceal: {n}"));
        }
        Ok(n as usize)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { ffi::opus_decoder_destroy(self.ptr) }
    }
}
