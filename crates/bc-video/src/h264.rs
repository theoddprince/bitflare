//! H.264 for Blu-ray: MKV stores NAL units length-prefixed with the parameter sets in the
//! track header (avcC). A Blu-ray stream needs Annex B start codes, an access unit delimiter
//! before every picture, and SPS/PPS repeated before every IDR picture.

use crate::bits::BitReader;

#[derive(Debug, thiserror::Error)]
#[error("H.264: {0}")]
pub struct H264Error(pub String);

fn err(m: impl Into<String>) -> H264Error {
    H264Error(m.into())
}

/// Decoder configuration from the MKV CodecPrivate (ISO/IEC 14496-15 avcC).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvcConfig {
    pub profile: u8,
    pub level: u8,
    pub nal_length_size: usize,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

impl AvcConfig {
    pub fn parse(d: &[u8]) -> Result<AvcConfig, H264Error> {
        if d.len() < 7 || d[0] != 1 {
            return Err(err("CodecPrivate is not an avcC record"));
        }
        let nal_length_size = (d[4] & 0x03) as usize + 1;
        let mut at = 5;
        let take_sets = |count: usize, at: &mut usize| -> Result<Vec<Vec<u8>>, H264Error> {
            let mut v = Vec::new();
            for _ in 0..count {
                let len = u16::from_be_bytes([*d.get(*at).ok_or_else(|| err("short avcC"))?, *d.get(*at + 1).ok_or_else(|| err("short avcC"))?]) as usize;
                *at += 2;
                v.push(d.get(*at..*at + len).ok_or_else(|| err("short avcC"))?.to_vec());
                *at += len;
            }
            Ok(v)
        };
        let sps_count = (d[5] & 0x1F) as usize;
        at += 1;
        let sps = take_sets(sps_count, &mut at)?;
        let pps_count = *d.get(at).ok_or_else(|| err("short avcC"))? as usize;
        at += 1;
        let pps = take_sets(pps_count, &mut at)?;
        if sps.is_empty() || pps.is_empty() {
            return Err(err("avcC has no SPS or PPS"));
        }
        Ok(AvcConfig { profile: d[1], level: d[3], nal_length_size, sps, pps })
    }
}

/// What a Blu-ray authoring check needs from the SPS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpsInfo {
    pub profile: u8,
    pub level: u8,
    pub width: u32,
    pub height: u32,
    pub max_ref_frames: u32,
    pub frame_mbs_only: bool,
}

/// Removes emulation-prevention bytes (00 00 03 -> 00 00).
fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

fn skip_scaling_list(r: &mut BitReader, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            next = (last + r.se()? + 256) % 256;
        }
        last = if next == 0 { last } else { next };
    }
    Some(())
}

pub fn parse_sps(nal: &[u8]) -> Option<SpsInfo> {
    let rbsp = unescape(nal);
    let mut r = BitReader::new(&rbsp);
    r.skip(8)?; // NAL header
    let profile = r.get(8)? as u8;
    r.skip(8)?; // constraint flags
    let level = r.get(8)? as u8;
    r.ue()?; // seq_parameter_set_id
    let mut chroma_format_idc = 1;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.skip(1)?;
        }
        r.ue()?; // bit_depth_luma
        r.ue()?; // bit_depth_chroma
        r.skip(1)?; // qpprime_y_zero_transform_bypass
        if r.get(1)? == 1 {
            let lists = if chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..lists {
                if r.get(1)? == 1 {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    let poc_type = r.ue()?;
    if poc_type == 0 {
        r.ue()?;
    } else if poc_type == 1 {
        r.skip(1)?;
        r.se()?;
        r.se()?;
        let n = r.ue()?;
        for _ in 0..n {
            r.se()?;
        }
    }
    let max_ref_frames = r.ue()?;
    r.skip(1)?; // gaps_in_frame_num_allowed
    let w_mbs = r.ue()? + 1;
    let h_map = r.ue()? + 1;
    let frame_mbs_only = r.get(1)? == 1;
    if !frame_mbs_only {
        r.skip(1)?;
    }
    r.skip(1)?; // direct_8x8_inference
    let (mut crop_l, mut crop_r, mut crop_t, mut crop_b) = (0, 0, 0, 0);
    if r.get(1)? == 1 {
        crop_l = r.ue()?;
        crop_r = r.ue()?;
        crop_t = r.ue()?;
        crop_b = r.ue()?;
    }
    let (sub_w, sub_h) = match chroma_format_idc {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let frame_h_mul = if frame_mbs_only { 1 } else { 2 };
    let width = w_mbs * 16 - sub_w * (crop_l + crop_r);
    let height = h_map * 16 * frame_h_mul - sub_h * frame_h_mul * (crop_t + crop_b);
    Some(SpsInfo { profile, level, width, height, max_ref_frames, frame_mbs_only })
}

/// The access unit delimiter: primary_pic_type 7 (any slice type) and the stop bit.
pub const AUD: [u8; 6] = [0, 0, 0, 1, 0x09, 0xF0];

/// One picture converted for a Blu-ray stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnit {
    pub data: Vec<u8>,
    pub idr: bool,
    /// An I or IDR picture: a place playback can start from (entry point).
    pub intra: bool,
}

/// Slice type of a coded slice NAL (0=P, 1=B, 2=I, 3=SP, 4=SI), from its header.
fn slice_type(nal: &[u8]) -> Option<u32> {
    let head = unescape(&nal[..nal.len().min(32)]);
    let mut r = BitReader::new(&head);
    r.skip(8)?;
    r.ue()?; // first_mb_in_slice
    Some(r.ue()? % 5)
}

/// Converts one MKV video frame (length-prefixed NAL units) to an Annex B access unit with an
/// AUD in front and the parameter sets before IDR pictures.
pub fn convert_frame(cfg: &AvcConfig, frame: &[u8]) -> Result<AccessUnit, H264Error> {
    let mut nals = Vec::new();
    let mut at = 0;
    while at + cfg.nal_length_size <= frame.len() {
        let len = frame[at..at + cfg.nal_length_size].iter().fold(0usize, |v, &b| (v << 8) | b as usize);
        at += cfg.nal_length_size;
        let nal = frame.get(at..at + len).ok_or_else(|| err("NAL unit runs past the end of the frame"))?;
        at += len;
        if !nal.is_empty() {
            nals.push(nal);
        }
    }
    let kind = |n: &[u8]| n[0] & 0x1F;
    let idr = nals.iter().any(|n| kind(n) == 5);
    let intra = idr
        || nals
            .iter()
            .filter(|n| matches!(kind(n), 1 | 5))
            .all(|n| slice_type(n).is_some_and(|t| t == 2 || t == 4))
            && nals.iter().any(|n| kind(n) == 1);
    let has_sps = nals.iter().any(|n| kind(n) == 7);
    let mut data = Vec::with_capacity(frame.len() + 64);
    data.extend_from_slice(&AUD);
    let push = |data: &mut Vec<u8>, n: &[u8]| {
        data.extend_from_slice(&[0, 0, 0, 1]);
        data.extend_from_slice(n);
    };
    // SEI and other prefix NALs keep their place before the parameter sets would go.
    let mut params_written = false;
    for n in &nals {
        match kind(n) {
            9 => continue, // the stream's own AUD: ours replaces it
            1 | 5 if idr && !has_sps && !params_written => {
                for s in &cfg.sps {
                    push(&mut data, s);
                }
                for p in &cfg.pps {
                    push(&mut data, p);
                }
                params_written = true;
                push(&mut data, n);
            }
            _ => push(&mut data, n),
        }
    }
    Ok(AccessUnit { data, idr, intra })
}

#[cfg(test)]
mod tests {
    use super::*;

    // A real 1080p High-profile SPS (level 4.0) and a PPS.
    const SPS: [u8; 25] = [0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9, 0x40, 0x78, 0x02, 0x27, 0xE5, 0xC0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xC8, 0x3C, 0x60];
    const PPS: [u8; 4] = [0x68, 0xEB, 0xE3, 0xCB];

    fn avcc() -> Vec<u8> {
        let mut v = vec![1, 0x64, 0x00, 0x28, 0xFF, 0xE1];
        v.extend((SPS.len() as u16).to_be_bytes());
        v.extend(SPS);
        v.push(1);
        v.extend((PPS.len() as u16).to_be_bytes());
        v.extend(PPS);
        v
    }

    fn frame(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter().flat_map(|n| (n.len() as u32).to_be_bytes().into_iter().chain(n.iter().copied())).collect()
    }

    #[test]
    fn parses_avcc_and_sps() {
        let cfg = AvcConfig::parse(&avcc()).unwrap();
        assert_eq!((cfg.profile, cfg.level, cfg.nal_length_size), (100, 40, 4));
        let s = parse_sps(&cfg.sps[0]).unwrap();
        assert_eq!((s.width, s.height), (1920, 1080));
        assert!(s.frame_mbs_only);
    }

    #[test]
    fn idr_gets_aud_and_parameter_sets() {
        let cfg = AvcConfig::parse(&avcc()).unwrap();
        // SEI, then an IDR slice (first_mb 0 -> '1', slice_type 7 -> '0001000').
        let sei: &[u8] = &[0x06, 0x05, 0x01, 0x80];
        let idr: &[u8] = &[0x65, 0b1000_1000, 0x00];
        let au = convert_frame(&cfg, &frame(&[sei, idr])).unwrap();
        assert!(au.idr && au.intra);
        let mut want = AUD.to_vec();
        for n in [sei, &SPS[..], &PPS[..], idr] {
            want.extend([0, 0, 0, 1]);
            want.extend(n);
        }
        assert_eq!(au.data, want);
    }

    #[test]
    fn p_and_i_slices_are_told_apart() {
        let cfg = AvcConfig::parse(&avcc()).unwrap();
        // Non-IDR slice: first_mb 0 ('1'), slice_type 5 (P) = '00110'.
        let p = convert_frame(&cfg, &frame(&[&[0x41, 0b1001_1000]])).unwrap();
        assert!(!p.idr && !p.intra);
        // slice_type 7 (I) = '0001000'.
        let i = convert_frame(&cfg, &frame(&[&[0x41, 0b1000_1000, 0]])).unwrap();
        assert!(!i.idr && i.intra);
        // Old AUDs in the stream are dropped.
        let with_aud = convert_frame(&cfg, &frame(&[&[0x09, 0x30], &[0x41, 0b1001_1000]])).unwrap();
        assert_eq!(with_aud.data.windows(2).filter(|w| *w == [1, 0x09]).count(), 1);
    }
}
