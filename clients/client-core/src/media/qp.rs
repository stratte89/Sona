//! The quantiser an H.264 encoder chose for a picture, read back out of what it wrote.
//!
//! The uplink controller needs to know whether the screen encoder is coping with the
//! size it has been given (see `uplink::Path::coded`): a picture that is not moving is
//! drawn sharp at almost any bitrate, one in fast motion at a size too large for the
//! rate is a picture of blocks — and the encoder's quantiser is what tells the two
//! apart, measured, where no table of bitrate against width can. Every backend hands
//! back the same thing (an Annex-B access unit through `video::H264Encode`), so the
//! quantiser is read from that, here, rather than asked of each backend through an API
//! some of them do not have.
//!
//! What is read: the sequence and picture parameter sets as far as the slice header
//! needs them, and the first slice header of each access unit as far as
//! `slice_qp_delta`. `QP = 26 + pic_init_qp_minus26 + slice_qp_delta`. That is the
//! picture's base quantiser; an encoder may move individual macroblocks off it, and
//! this does not look that far — it is the rate controller's decision for the picture
//! that is wanted, and that is the slice's.
//!
//! The bytes are our own encoder's, but are treated as anything else from outside:
//! every read is bounded by the buffer, no loop runs longer than the bits it consumes
//! (or a fixed cap), arithmetic is on ranges checked first, and anything this does not
//! follow — scaling matrices, interlaced (field) coding, slice groups, weighted
//! prediction, data partitioning, separate colour planes, parameter-set ids that do not
//! match — is `None`, never a guess.

/// How much of a NAL unit is unescaped and read. A slice header up to `slice_qp_delta`
/// is a few dozen bits; a sequence parameter set up to `frame_mbs_only_flag` a few
/// dozen bytes. Bounding it keeps a large slice from being copied to read its header.
const HEAD: usize = 128;

/// One encoded stream's parameter sets, remembered between access units: an encoder
/// sends them with its keyframes, and every picture after refers to them.
#[derive(Default)]
pub struct SliceQp {
    sps: Option<Sps>,
    pps: Option<Pps>,
}

#[derive(Clone, Copy)]
struct Sps {
    id: u32,
    log2_max_frame_num: u32,
    poc_type: u32,
    log2_max_poc_lsb: u32,
    delta_pic_order_always_zero: bool,
}

#[derive(Clone, Copy)]
struct Pps {
    id: u32,
    sps_id: u32,
    cabac: bool,
    bottom_field_pic_order: bool,
    weighted_pred: bool,
    weighted_bipred_idc: u32,
    pic_init_qp: i32,
    redundant_pic_cnt: bool,
}

impl SliceQp {
    pub fn new() -> SliceQp {
        SliceQp::default()
    }

    /// The quantiser of the first slice of an access unit, learning any parameter sets
    /// that come with it. `None` when there is no slice in it, or it cannot be read.
    pub fn read(&mut self, au: &[u8]) -> Option<u8> {
        for nal in Nals(au) {
            let Some((&header, body)) = nal.split_first() else {
                continue;
            };
            if header & 0x80 != 0 {
                return None; // forbidden_zero_bit: not H.264 as far as this goes
            }
            let ref_idc = (header >> 5) & 3;
            match header & 31 {
                7 => self.sps = sps(body),
                8 => self.pps = pps(body),
                // Coded slices, non-IDR and IDR: the first is the answer, and nothing
                // after it is looked at. (Parameter sets come before the slices that
                // use them.)
                1 | 5 => return self.slice(body, header & 31 == 5, ref_idc),
                // Data partitioning: the header is in partition A, but nothing here
                // makes that and nothing here follows it.
                2..=4 => return None,
                _ => {}
            }
        }
        None
    }

    fn slice(&self, body: &[u8], idr: bool, ref_idc: u8) -> Option<u8> {
        let (sps, pps) = (self.sps?, self.pps?);
        let mut b = Bits::new(body);
        b.ue()?; // first_mb_in_slice
        let slice_type = b.ue()?;
        if slice_type > 9 {
            return None;
        }
        // P, B, I, SP, SI; 5..=9 are the same five, "all slices of the picture alike".
        let kind = slice_type % 5;
        let (p, bi, intra) = (kind == 0 || kind == 3, kind == 1, kind == 2 || kind == 4);
        if b.ue()? != pps.id || pps.sps_id != sps.id {
            return None;
        }
        b.skip(sps.log2_max_frame_num)?; // frame_num (frame_mbs_only: no field flags)
        if idr {
            b.ue()?; // idr_pic_id
        }
        match sps.poc_type {
            0 => {
                b.skip(sps.log2_max_poc_lsb)?;
                if pps.bottom_field_pic_order {
                    b.se()?; // delta_pic_order_cnt_bottom
                }
            }
            1 if !sps.delta_pic_order_always_zero => {
                b.se()?;
                if pps.bottom_field_pic_order {
                    b.se()?;
                }
            }
            _ => {}
        }
        if pps.redundant_pic_cnt {
            b.ue()?;
        }
        if bi {
            b.skip(1)?; // direct_spatial_mv_pred_flag
        }
        if (p || bi) && b.flag()? {
            // num_ref_idx_active_override: l0, and l1 for B
            b.ue()?;
            if bi {
                b.ue()?;
            }
        }
        // ref_pic_list_modification, l0 and (B) l1.
        if !intra {
            for _ in 0..if bi { 2 } else { 1 } {
                if b.flag()? {
                    let mut ops = 0;
                    loop {
                        match b.ue()? {
                            0..=2 => {
                                b.ue()?;
                            }
                            3 => break,
                            _ => return None,
                        }
                        ops += 1;
                        if ops > 64 {
                            return None;
                        }
                    }
                }
            }
        }
        if (pps.weighted_pred && p) || (pps.weighted_bipred_idc == 1 && bi) {
            return None; // pred_weight_table: not followed
        }
        // dec_ref_pic_marking
        if ref_idc != 0 {
            if idr {
                b.skip(2)?; // no_output_of_prior_pics, long_term_reference
            } else if b.flag()? {
                let mut ops = 0;
                loop {
                    match b.ue()? {
                        0 => break,
                        1 | 2 | 4 | 6 => {
                            b.ue()?;
                        }
                        3 => {
                            b.ue()?;
                            b.ue()?;
                        }
                        5 => {}
                        _ => return None,
                    }
                    ops += 1;
                    if ops > 64 {
                        return None;
                    }
                }
            }
        }
        if pps.cabac && !intra {
            b.ue()?; // cabac_init_idc
        }
        // `slice_qp_delta` is whatever the bits say — up to about 2^31 either way — so the
        // sum is checked, not trusted to land in range.
        let qp = (26 + pps.pic_init_qp).checked_add(b.se()?)?;
        u8::try_from(qp).ok().filter(|qp| *qp <= 51)
    }
}

/// Sequence parameter set, as far as `frame_mbs_only_flag`.
fn sps(body: &[u8]) -> Option<Sps> {
    let mut b = Bits::new(body);
    let profile = b.bits(8)?;
    b.skip(16)?; // constraint flags, level
    let id = b.ue()?;
    if id > 31 {
        return None;
    }
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format = b.ue()?;
        if chroma_format == 3 && b.flag()? {
            return None; // separate colour planes: a colour_plane_id in every slice
        }
        b.ue()?; // bit_depth_luma
        b.ue()?; // bit_depth_chroma
        b.skip(1)?; // qpprime_y_zero_transform_bypass
        if b.flag()? {
            return None; // scaling matrices
        }
    }
    let log2_max_frame_num = b.ue()?.checked_add(4).filter(|n| *n <= 16)?;
    let poc_type = b.ue()?;
    let (mut log2_max_poc_lsb, mut delta_pic_order_always_zero) = (0, false);
    match poc_type {
        0 => log2_max_poc_lsb = b.ue()?.checked_add(4).filter(|n| *n <= 16)?,
        1 => {
            delta_pic_order_always_zero = b.flag()?;
            b.se()?; // offset_for_non_ref_pic
            b.se()?; // offset_for_top_to_bottom_field
            let cycle = b.ue()?;
            if cycle > 255 {
                return None;
            }
            for _ in 0..cycle {
                b.se()?;
            }
        }
        2 => {}
        _ => return None,
    }
    b.ue()?; // max_num_ref_frames
    b.skip(1)?; // gaps_in_frame_num_value_allowed
    b.ue()?; // pic_width_in_mbs_minus1
    b.ue()?; // pic_height_in_map_units_minus1
    if !b.flag()? {
        return None; // field coding possible: field flags in every slice
    }
    Some(Sps {
        id,
        log2_max_frame_num,
        poc_type,
        log2_max_poc_lsb,
        delta_pic_order_always_zero,
    })
}

/// Picture parameter set, as far as `redundant_pic_cnt_present_flag`.
fn pps(body: &[u8]) -> Option<Pps> {
    let mut b = Bits::new(body);
    let id = b.ue()?;
    let sps_id = b.ue()?;
    if id > 255 || sps_id > 31 {
        return None;
    }
    let cabac = b.flag()?;
    let bottom_field_pic_order = b.flag()?;
    if b.ue()? != 0 {
        return None; // slice groups
    }
    b.ue()?; // num_ref_idx_l0_default_active_minus1
    b.ue()?; // num_ref_idx_l1_default_active_minus1
    let weighted_pred = b.flag()?;
    let weighted_bipred_idc = b.bits(2)?;
    let pic_init_qp = b.se()?;
    if !(-26..=25).contains(&pic_init_qp) {
        return None;
    }
    b.se()?; // pic_init_qs_minus26
    b.se()?; // chroma_qp_index_offset
    b.skip(2)?; // deblocking_filter_control_present, constrained_intra_pred
    let redundant_pic_cnt = b.flag()?;
    Some(Pps {
        id,
        sps_id,
        cabac,
        bottom_field_pic_order,
        weighted_pred,
        weighted_bipred_idc,
        pic_init_qp,
        redundant_pic_cnt,
    })
}

/// The NAL units of an Annex-B access unit, without their start codes.
struct Nals<'a>(&'a [u8]);

impl<'a> Iterator for Nals<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let start = start_code(self.0)? + 3;
        let rest = &self.0[start..];
        let end = start_code(rest).unwrap_or(rest.len());
        self.0 = &rest[end..];
        // A four-byte start code leaves its leading zero on the unit before; so do
        // trailing zeros. Neither belongs to the unit.
        let mut nal = &rest[..end];
        while let [head @ .., 0] = nal {
            nal = head;
        }
        Some(nal)
    }
}

/// Offset of the next `00 00 01`.
fn start_code(data: &[u8]) -> Option<usize> {
    data.windows(3).position(|w| w == [0, 0, 1])
}

/// Exp-Golomb and fixed-width reads over the start of a NAL unit, emulation prevention
/// removed.
struct Bits {
    data: [u8; HEAD],
    len: usize,
    pos: usize,
}

impl Bits {
    fn new(nal: &[u8]) -> Bits {
        let mut data = [0u8; HEAD];
        let mut len = 0;
        let mut zeros = 0;
        for &byte in nal {
            if len == HEAD {
                break;
            }
            if zeros >= 2 && byte == 3 {
                zeros = 0;
                continue; // emulation_prevention_three_byte
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            data[len] = byte;
            len += 1;
        }
        Bits { data, len, pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data[..self.len].get(self.pos / 8)?;
        let bit = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(bit as u32)
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.bit()? == 1)
    }

    /// `n` bits, most significant first; `n` at most 32.
    fn bits(&mut self, n: u32) -> Option<u32> {
        if n > 32 {
            return None;
        }
        let mut v = 0u64;
        for _ in 0..n {
            v = (v << 1) | self.bit()? as u64;
        }
        u32::try_from(v).ok()
    }

    fn skip(&mut self, n: u32) -> Option<()> {
        let to = self.pos.checked_add(n as usize)?;
        (to <= self.len * 8).then(|| self.pos = to)
    }

    /// ue(v). At most 31 leading zeros (a value that fits 32 bits).
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = self.bits(zeros)? as u64;
        u32::try_from((1u64 << zeros) - 1 + rest).ok()
    }

    /// se(v), as an `i32` (every value a 32-bit ue(v) maps to fits).
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()? as i64;
        let v = if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) };
        i32::try_from(v).ok()
    }
}

#[cfg(test)]
mod tests;
