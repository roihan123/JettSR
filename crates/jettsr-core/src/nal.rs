//! Annex-B NAL unit parsing and AVCC / HVCC container configuration builders.

/// Iterate raw NAL unit slices (without start codes) inside an Annex-B byte stream.
pub fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let len = data.len();

    let find_start_code = |buf: &[u8], from: usize| -> Option<(usize, usize)> {
        let mut idx = from;
        while idx + 2 < buf.len() {
            if buf[idx] == 0 && buf[idx + 1] == 0 {
                if buf[idx + 2] == 1 {
                    return Some((idx, 3));
                }
                if idx + 3 < buf.len() && buf[idx + 2] == 0 && buf[idx + 3] == 1 {
                    return Some((idx, 4));
                }
            }
            idx += 1;
        }
        None
    };

    let Some((first_pos, first_sc_len)) = find_start_code(data, 0) else {
        if !data.is_empty() {
            nals.push(data);
        }
        return nals;
    };

    let mut i = first_pos + first_sc_len;
    while i < len {
        match find_start_code(data, i) {
            Some((next_pos, next_sc_len)) => {
                if next_pos > i {
                    nals.push(&data[i..next_pos]);
                }
                i = next_pos + next_sc_len;
            }
            None => {
                if i < len {
                    nals.push(&data[i..len]);
                }
                break;
            }
        }
    }

    nals
}

#[inline]
pub fn h264_nal_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|b| b & 0x1F)
}

#[inline]
pub fn hevc_nal_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|b| (b >> 1) & 0x3F)
}

pub fn is_h264_idr(annex_b: &[u8]) -> bool {
    split_annex_b_nals(annex_b)
        .into_iter()
        .any(|nal| h264_nal_type(nal) == Some(5))
}

pub fn is_hevc_irap(annex_b: &[u8]) -> bool {
    split_annex_b_nals(annex_b)
        .into_iter()
        .any(|nal| matches!(hevc_nal_type(nal), Some(16..=21)))
}

pub fn extract_h264_sps_pps(annex_b: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut sps = None;
    let mut pps = None;
    for nal in split_annex_b_nals(annex_b) {
        match h264_nal_type(nal) {
            Some(7) if sps.is_none() => sps = Some(nal.to_vec()),
            Some(8) if pps.is_none() => pps = Some(nal.to_vec()),
            _ => {}
        }
    }
    Some((sps?, pps?))
}

pub fn extract_hevc_vps_sps_pps(annex_b: &[u8]) -> Option<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let mut vps = None;
    let mut sps = None;
    let mut pps = None;
    for nal in split_annex_b_nals(annex_b) {
        match hevc_nal_type(nal) {
            Some(32) if vps.is_none() => vps = Some(nal.to_vec()),
            Some(33) if sps.is_none() => sps = Some(nal.to_vec()),
            Some(34) if pps.is_none() => pps = Some(nal.to_vec()),
            _ => {}
        }
    }
    Some((vps?, sps?, pps?))
}

/// Convert an Annex-B bitstream into 4-byte big-endian length-prefixed NALs (AVCC / HVCC format).
/// Optionally strips AUD/parameter-set NALs (useful when muxing MP4/MKV where config lives in CodecPrivate).
pub fn annex_b_to_length_prefixed(annex_b: &[u8], strip_param_sets: bool, is_hevc: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(annex_b.len() + 16);
    annex_b_to_length_prefixed_into(annex_b, &mut out, strip_param_sets, is_hevc);
    out
}

/// Zero-allocation streaming Annex-B -> 4-byte length-prefixed converter reusing `out`.
pub fn annex_b_to_length_prefixed_into(
    annex_b: &[u8],
    out: &mut Vec<u8>,
    strip_param_sets: bool,
    is_hevc: bool,
) {
    out.clear();
    let len = annex_b.len();
    if len == 0 {
        return;
    }

    #[inline]
    fn find_sc(buf: &[u8], from: usize) -> Option<(usize, usize)> {
        let mut idx = from;
        let limit = buf.len();
        while idx + 2 < limit {
            if buf[idx] == 0 && buf[idx + 1] == 0 {
                if buf[idx + 2] == 1 {
                    return Some((idx, 3));
                }
                if idx + 3 < limit && buf[idx + 2] == 0 && buf[idx + 3] == 1 {
                    return Some((idx, 4));
                }
            }
            idx += 1;
        }
        None
    }

    #[inline]
    fn push_nal(nal: &[u8], out: &mut Vec<u8>, strip_param_sets: bool, is_hevc: bool) {
        if nal.is_empty() {
            return;
        }
        if strip_param_sets {
            if is_hevc {
                if matches!(hevc_nal_type(nal), Some(32 | 33 | 34 | 35)) {
                    return;
                }
            } else if matches!(h264_nal_type(nal), Some(7 | 8 | 9)) {
                return;
            }
        }
        let nlen = nal.len() as u32;
        out.extend_from_slice(&nlen.to_be_bytes());
        out.extend_from_slice(nal);
    }

    let Some((first_pos, first_sc_len)) = find_sc(annex_b, 0) else {
        push_nal(annex_b, out, strip_param_sets, is_hevc);
        return;
    };

    let mut i = first_pos + first_sc_len;
    while i < len {
        match find_sc(annex_b, i) {
            Some((next_pos, next_sc_len)) => {
                if next_pos > i {
                    push_nal(&annex_b[i..next_pos], out, strip_param_sets, is_hevc);
                }
                i = next_pos + next_sc_len;
            }
            None => {
                if i < len {
                    push_nal(&annex_b[i..len], out, strip_param_sets, is_hevc);
                }
                break;
            }
        }
    }
}

/// Build an ISO/IEC 14496-15 `AVCDecoderConfigurationRecord` (`avcC`) for MKV `V_MPEG4/ISO/AVC`.
pub fn build_avcc(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let profile = sps.get(1).copied().unwrap_or(100); // High
    let compat = sps.get(2).copied().unwrap_or(0);
    let level = sps.get(3).copied().unwrap_or(42);

    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.push(profile);
    out.push(compat);
    out.push(level);
    out.push(0xFF); // 6 bits reserved (1s) + lengthSizeMinusOne = 3 (4-byte NAL lengths)
    out.push(0xE1); // 3 bits reserved (1s) + numOfSequenceParameterSets = 1
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1); // numOfPictureParameterSets = 1
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    out
}

/// Build an ISO/IEC 14496-15 `HEVCDecoderConfigurationRecord` (`hvcC`) for MKV `V_MPEGH/ISO/HEVC`.
pub fn build_hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Vec<u8> {
    // Parse profile_tier_level from SPS RBSP if available; otherwise use safe Main-profile defaults.
    let ptl = parse_hevc_ptl_from_sps(sps).unwrap_or(HevcPtl {
        general_profile_space_tier_idc: 0x01, // Main profile
        general_profile_compatibility_flags: 0x6000_0000,
        general_constraint_indicator_flags: [0x90, 0x00, 0x00, 0x00, 0x00, 0x00],
        general_level_idc: 120, // Level 4.0
        chroma_format_idc: 1,   // 4:2:0
        bit_depth_luma_minus8: 0,
        bit_depth_chroma_minus8: 0,
    });

    let mut out = Vec::with_capacity(38 + vps.len() + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.push(ptl.general_profile_space_tier_idc);
    out.extend_from_slice(&ptl.general_profile_compatibility_flags.to_be_bytes());
    out.extend_from_slice(&ptl.general_constraint_indicator_flags);
    out.push(ptl.general_level_idc);
    out.extend_from_slice(&0xF000u16.to_be_bytes()); // min_spatial_segmentation_idc = 0
    out.push(0xFC); // parallelismType = 0
    out.push(0xFC | (ptl.chroma_format_idc & 0x03));
    out.push(0xF8 | (ptl.bit_depth_luma_minus8 & 0x07));
    out.push(0xF8 | (ptl.bit_depth_chroma_minus8 & 0x07));
    out.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate = 0 (unspecified)
    out.push(0x0F); // constantFrameRate=0, numTemporalLayers=1, temporalIdNested=1, lengthSizeMinusOne=3 (4 bytes)
    out.push(3); // numOfArrays = 3 (VPS, SPS, PPS)

    // Array 0: VPS (NAL type 32)
    out.push(0x80 | 32);
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(vps.len() as u16).to_be_bytes());
    out.extend_from_slice(vps);

    // Array 1: SPS (NAL type 33)
    out.push(0x80 | 33);
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);

    // Array 2: PPS (NAL type 34)
    out.push(0x80 | 34);
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);

    out
}

struct HevcPtl {
    general_profile_space_tier_idc: u8,
    general_profile_compatibility_flags: u32,
    general_constraint_indicator_flags: [u8; 6],
    general_level_idc: u8,
    chroma_format_idc: u8,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
}

/// Remove emulation prevention bytes (0x00 0x00 0x03 -> 0x00 0x00) to obtain RBSP bytes.
fn nal_to_rbsp(nal: &[u8]) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(nal.len());
    let mut zeros = 0u8;
    for &b in nal {
        if zeros == 2 && b == 3 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        if b == 0 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
    }
    rbsp
}

fn parse_hevc_ptl_from_sps(sps: &[u8]) -> Option<HevcPtl> {
    // HEVC NAL header is 2 bytes; after that:
    // sps_video_parameter_set_id (4 bits) + sps_max_sub_layers_minus1 (3 bits) + sps_temporal_id_nesting_flag (1 bit) = 1 byte
    // Immediately followed by 12 bytes of general profile_tier_level!
    let rbsp = nal_to_rbsp(sps);
    if rbsp.len() < 15 {
        return None;
    }
    let general_profile_space_tier_idc = rbsp[3];
    let general_profile_compatibility_flags =
        u32::from_be_bytes([rbsp[4], rbsp[5], rbsp[6], rbsp[7]]);
    let general_constraint_indicator_flags = [
        rbsp[8], rbsp[9], rbsp[10], rbsp[11], rbsp[12], rbsp[13],
    ];
    let general_level_idc = rbsp[14];

    // Check Main10 profile (idc == 2) for 10-bit hint
    let profile_idc = general_profile_space_tier_idc & 0x1F;
    let bit_depth_minus8 = if profile_idc == 2 { 2 } else { 0 };

    Some(HevcPtl {
        general_profile_space_tier_idc,
        general_profile_compatibility_flags,
        general_constraint_indicator_flags,
        general_level_idc,
        chroma_format_idc: 1,
        bit_depth_luma_minus8: bit_depth_minus8,
        bit_depth_chroma_minus8: bit_depth_minus8,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_3_and_4_byte_start_codes() {
        let stream = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2A, // SPS
            0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, // PPS
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, // IDR
        ];
        let nals = split_annex_b_nals(&stream);
        assert_eq!(nals.len(), 3);
        assert_eq!(h264_nal_type(nals[0]), Some(7));
        assert_eq!(h264_nal_type(nals[1]), Some(8));
        assert_eq!(h264_nal_type(nals[2]), Some(5));
        assert!(is_h264_idr(&stream));

        let (sps, pps) = extract_h264_sps_pps(&stream).unwrap();
        let avcc = build_avcc(&sps, &pps);
        assert_eq!(avcc[0], 1);
        assert_eq!(avcc[1], 0x64); // High profile
        assert_eq!(avcc[3], 0x2A); // Level 4.2

        let avcc_frame = annex_b_to_length_prefixed(&stream, true, false);
        assert_eq!(avcc_frame, [0, 0, 0, 3, 0x65, 0x88, 0x84]);
    }

    #[test]
    fn builds_valid_hvcc_from_vps_sps_pps() {
        let mut sps = vec![0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00];
        sps.extend_from_slice(&[0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 120]);
        let vps = vec![0x40, 0x01, 0x0C, 0x01];
        let pps = vec![0x44, 0x01, 0xC1, 0x73];

        let mut stream = Vec::new();
        for nal in [&vps, &sps, &pps] {
            stream.extend_from_slice(&[0, 0, 0, 1]);
            stream.extend_from_slice(nal);
        }
        let (v, s, p) = extract_hevc_vps_sps_pps(&stream).unwrap();
        let hvcc = build_hvcc(&v, &s, &p);
        assert_eq!(hvcc[0], 1);
        assert_eq!(hvcc[12], 120); // level 4.0
        assert_eq!(hvcc[22], 3); // 3 NAL arrays
    }
}
