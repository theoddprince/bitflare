//! A minimal H.264 writer for a solid-colour still picture, used as the menu background
//! (the menu itself is drawn by the interactive graphics stream on top of it).
//!
//! No encoder is needed: macroblock 0 is I_PCM (raw samples of the colour) and every other
//! macroblock is Intra 16x16 DC with no residual, so it predicts the same colour from its
//! neighbours. Later frames are P frames made of one skip run. Main profile, CAVLC.

use crate::bits::{BitWriter, escape_nal};
use crate::h264::AUD;

const W_MBS: u32 = 120; // 1920 / 16
const H_MBS: u32 = 68; // 1088 / 16, cropped to 1080
const MBS: u32 = W_MBS * H_MBS;

fn nal(ref_idc: u8, kind: u8, rbsp: Vec<u8>) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 1, (ref_idc << 5) | kind];
    v.extend(escape_nal(&rbsp));
    v
}

fn sps() -> Vec<u8> {
    let mut w = BitWriter::new();
    w.u8(77); // Main profile
    w.u8(0); // constraint flags
    w.u8(41); // level 4.1
    w.ue(0); // seq_parameter_set_id
    w.ue(0); // log2_max_frame_num_minus4 -> 16
    w.ue(2); // pic_order_cnt_type 2: output order = decode order
    w.ue(1); // max_num_ref_frames
    w.put(1, 0); // gaps_in_frame_num_value_allowed_flag
    w.ue(W_MBS - 1);
    w.ue(H_MBS - 1);
    w.put(1, 1); // frame_mbs_only_flag
    w.put(1, 1); // direct_8x8_inference_flag
    w.put(1, 1); // frame_cropping_flag
    w.ue(0);
    w.ue(0);
    w.ue(0);
    w.ue(4); // crop 8 lines at the bottom (units of 2)
    w.put(1, 1); // vui_parameters_present_flag
    w.put(1, 1); // aspect_ratio_info_present_flag
    w.u8(1); // 1:1 sample aspect ratio
    w.put(1, 0); // overscan_info_present_flag
    w.put(1, 1); // video_signal_type_present_flag
    w.put(3, 5); // video_format: unspecified
    w.put(1, 0); // full range: no
    w.put(1, 1); // colour_description_present_flag
    w.u8(1); // BT.709 primaries
    w.u8(1); // BT.709 transfer
    w.u8(1); // BT.709 matrix
    w.put(1, 0); // chroma_loc_info_present_flag
    w.put(1, 1); // timing_info_present_flag
    w.u32(1); // num_units_in_tick
    w.u32(48); // time_scale: 24 frames/s
    w.put(1, 1); // fixed_frame_rate_flag
    w.put(1, 0); // nal_hrd_parameters_present_flag
    w.put(1, 0); // vcl_hrd_parameters_present_flag
    w.put(1, 0); // pic_struct_present_flag
    w.put(1, 0); // bitstream_restriction_flag
    w.trailing();
    nal(3, 7, w.into_bytes())
}

fn pps() -> Vec<u8> {
    let mut w = BitWriter::new();
    w.ue(0); // pic_parameter_set_id
    w.ue(0); // seq_parameter_set_id
    w.put(1, 0); // CAVLC
    w.put(1, 0); // bottom_field_pic_order_in_frame_present_flag
    w.ue(0); // num_slice_groups_minus1
    w.ue(0); // num_ref_idx_l0_default_active_minus1
    w.ue(0); // num_ref_idx_l1_default_active_minus1
    w.put(1, 0); // weighted_pred_flag
    w.put(2, 0); // weighted_bipred_idc
    w.se(0); // pic_init_qp_minus26
    w.se(0); // pic_init_qs_minus26
    w.se(0); // chroma_qp_index_offset
    w.put(1, 1); // deblocking_filter_control_present_flag
    w.put(1, 0); // constrained_intra_pred_flag
    w.put(1, 0); // redundant_pic_cnt_present_flag
    w.trailing();
    nal(3, 8, w.into_bytes())
}

/// coeff_token for TotalCoeff = 0, TrailingOnes = 0, by nC range (ITU-T H.264 table 9-5).
fn empty_coeff_token(w: &mut BitWriter, nc: u32) {
    match nc {
        0..=1 => w.put(1, 1),
        2..=3 => w.put(2, 0b11),
        4..=7 => w.put(4, 0b1111),
        _ => w.put(6, 0b000011),
    }
}

fn idr(y: u8, cb: u8, cr: u8) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.ue(0); // first_mb_in_slice
    w.ue(7); // slice_type: I (all slices)
    w.ue(0); // pic_parameter_set_id
    w.put(4, 0); // frame_num
    w.ue(0); // idr_pic_id
    w.put(1, 0); // no_output_of_prior_pics_flag
    w.put(1, 0); // long_term_reference_flag
    w.se(0); // slice_qp_delta
    w.ue(1); // disable_deblocking_filter_idc: off
    for mb in 0..MBS {
        if mb == 0 {
            w.ue(25); // I_PCM
            while !w.is_aligned() {
                w.put(1, 0);
            }
            w.bytes(&[y; 256]);
            w.bytes(&[cb; 64]);
            w.bytes(&[cr; 64]);
            continue;
        }
        // I_16x16, DC prediction, no chroma or luma AC coefficients: mb_type 1 + 2.
        w.ue(3);
        w.ue(0); // intra_chroma_pred_mode: DC
        w.se(0); // mb_qp_delta
        // The luma DC block is always coded. Its context nC comes from the neighbouring
        // blocks; the I_PCM macroblock counts as 16 coefficients, every other one as 0.
        let (row, col) = (mb / W_MBS, mb % W_MBS);
        let left = (col > 0).then(|| if mb - 1 == 0 { 16 } else { 0 });
        let top = (row > 0).then(|| if mb - W_MBS == 0 { 16 } else { 0 });
        let nc = match (left, top) {
            (Some(a), Some(b)) => (a + b + 1) >> 1,
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => 0,
        };
        empty_coeff_token(&mut w, nc);
    }
    w.trailing();
    nal(3, 5, w.into_bytes())
}

fn skip_frame(frame_num: u32) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.ue(0); // first_mb_in_slice
    w.ue(5); // slice_type: P (all slices)
    w.ue(0);
    w.put(4, (frame_num % 16) as u64);
    w.put(1, 0); // num_ref_idx_active_override_flag
    w.put(1, 0); // ref_pic_list_modification_flag_l0
    w.put(1, 0); // adaptive_ref_pic_marking_mode_flag
    w.se(0); // slice_qp_delta
    w.ue(1); // deblocking off
    w.ue(MBS); // mb_skip_run: the whole picture
    w.trailing();
    nal(2, 1, w.into_bytes())
}

/// `frames` access units (AUD included) showing one colour (Y, Cb, Cr). The first is an IDR.
pub fn still_frames(y: u8, cb: u8, cr: u8, frames: u32) -> Vec<Vec<u8>> {
    let mut out = Vec::with_capacity(frames as usize);
    let mut first = AUD.to_vec();
    first.extend(sps());
    first.extend(pps());
    first.extend(idr(y, cb, cr));
    out.push(first);
    for n in 1..frames {
        let mut f = AUD.to_vec();
        f.extend(skip_frame(n));
        out.push(f);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h264::parse_sps;

    #[test]
    fn sps_describes_1080p() {
        let s = sps();
        let info = parse_sps(&s[4..]).unwrap();
        assert_eq!((info.width, info.height, info.profile, info.level), (1920, 1080, 77, 41));
    }

    #[test]
    fn frames_are_small() {
        let f = still_frames(30, 135, 122, 24);
        assert_eq!(f.len(), 24);
        assert!(f[0].len() < 12_000, "IDR is {} bytes", f[0].len());
        assert!(f[1].len() < 32);
    }
}
