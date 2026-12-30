//! Pure-Rust, bounds-checked H.264 / HEVC Annex-B <-> AVCC/HVCC bitstream utilities.

use crate::error::{HwError, HwResult};
use crate::types::{ParameterSets, VideoCodec};

/// Parsed access unit extracted from an Annex-B bitstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAccessUnit {
    /// Extracted VPS/SPS/PPS if a complete parameter-set group was present in this access unit.
    pub parameter_sets: Option<ParameterSets>,
    /// 4-byte big-endian length-prefixed VCL/SEI NAL units ready for `CMSampleBuffer` / MF input.
    pub avcc_payload: Vec<u8>,
    /// `true` if any NAL unit in this access unit is an IDR / CRA / BLA random-access picture.
    pub is_keyframe: bool,
    /// `true` only if at least one NAL unit is a strict Instantaneous Decoding Refresh (IDR)
    /// picture (H.264 NAL type `5`; HEVC `IDR_W_RADL = 19` or `IDR_N_LP = 20`), excluding non-IDR
    /// IRAP pictures such as HEVC BLA (`16..=18`) and CRA (`21`).
    pub is_idr: bool,
    /// Number of non-parameter-set NAL units written into `avcc_payload`.
    pub vcl_nal_count: usize,
}

/// Returns `true` when `nal` (without Annex-B start code) is a strict IDR NAL unit
/// (H.264 NAL type `5`; HEVC `IDR_W_RADL = 19` or `IDR_N_LP = 20`), excluding HEVC BLA (`16..=18`)
/// and CRA (`21`) IRAP pictures.
pub fn is_strict_idr_nal(codec: VideoCodec, nal: &[u8]) -> bool {
    if nal.is_empty() {
        return false;
    }
    match codec {
        VideoCodec::H264 => (nal[0] & 0x1F) == 5,
        VideoCodec::Hevc => nal.len() >= 2 && matches!((nal[0] >> 1) & 0x3F, 19 | 20),
        VideoCodec::Av1 => false,
    }
}

/// Returns `true` when an Annex-B access unit contains at least one strict IDR NAL unit
/// (H.264 type `5`; HEVC types `19` or `20`), excluding HEVC BLA (`16..=18`) and CRA (`21`).
pub fn annex_b_has_strict_idr(codec: VideoCodec, annex_b: &[u8]) -> bool {
    split_annex_b(annex_b)
        .into_iter()
        .any(|nal| is_strict_idr_nal(codec, nal))
}

/// Splits an Annex-B byte stream into individual raw NAL unit slices (without start codes).
///
/// Accepts both 3-byte (`00 00 01`) and 4-byte (`00 00 00 01`) start codes.
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let len = data.len();
    let mut i = 0usize;

    // Locate the first start code.
    let mut nal_start = None;
    while i + 2 < len {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                nal_start = Some(i + 3);
                i += 3;
                break;
            }
            if i + 3 < len && data[i + 2] == 0 && data[i + 3] == 1 {
                nal_start = Some(i + 4);
                i += 4;
                break;
            }
        }
        i += 1;
    }

    let Some(mut start) = nal_start else {
        return nalus;
    };

    while i + 2 < len {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                let mut end = i;
                while end > start && data[end - 1] == 0 {
                    end -= 1;
                }
                if end > start {
                    nalus.push(&data[start..end]);
                }
                start = i + 3;
                i = start;
                continue;
            }
            if i + 3 < len && data[i + 2] == 0 && data[i + 3] == 1 {
                let mut end = i;
                while end > start && data[end - 1] == 0 {
                    end -= 1;
                }
                if end > start {
                    nalus.push(&data[start..end]);
                }
                start = i + 4;
                i = start;
                continue;
            }
        }
        i += 1;
    }

    if start < len {
        nalus.push(&data[start..len]);
    }
    nalus
}

/// Converts a length-prefixed AVCC/HVCC sample buffer into an Annex-B bitstream, optionally
/// prepending parameter sets (VPS/SPS/PPS) on keyframes.
pub fn avcc_to_annex_b(
    avcc: &[u8],
    nal_length_size: u8,
    param_sets: Option<&ParameterSets>,
) -> HwResult<Vec<u8>> {
    if !matches!(nal_length_size, 1 | 2 | 4) {
        return Err(HwError::InvalidInput(format!(
            "unsupported NAL length size {nal_length_size} (expected 1, 2, or 4)"
        )));
    }

    let prefix_len = param_sets.map_or(0, |ps| {
        ps.vps.as_ref().map_or(0, |v| v.len() + 4) + ps.sps.len() + 4 + ps.pps.len() + 4
    });
    let mut out = Vec::with_capacity(prefix_len + avcc.len() + 16);

    if let Some(ps) = param_sets {
        if let Some(vps) = &ps.vps
            && !vps.is_empty()
        {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(vps);
        }
        if !ps.sps.is_empty() {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&ps.sps);
        }
        if !ps.pps.is_empty() {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&ps.pps);
        }
    }

    let len_size = usize::from(nal_length_size);
    let mut offset = 0usize;
    while offset < avcc.len() {
        let end_hdr = offset.checked_add(len_size).ok_or_else(|| {
            HwError::InvalidInput("AVCC length header offset overflow".to_owned())
        })?;
        if end_hdr > avcc.len() {
            return Err(HwError::InvalidInput(format!(
                "truncated AVCC NAL length header at offset {offset} of {}",
                avcc.len()
            )));
        }
        let nal_len = match nal_length_size {
            1 => usize::from(avcc[offset]),
            2 => usize::from(u16::from_be_bytes([avcc[offset], avcc[offset + 1]])),
            4 => usize::try_from(u32::from_be_bytes([
                avcc[offset],
                avcc[offset + 1],
                avcc[offset + 2],
                avcc[offset + 3],
            ]))
            .map_err(|_| HwError::InvalidInput("NAL unit length overflows usize".to_owned()))?,
            _ => unreachable!(),
        };
        offset = end_hdr;

        let end_nal = offset
            .checked_add(nal_len)
            .ok_or_else(|| HwError::InvalidInput("AVCC NAL payload offset overflow".to_owned()))?;
        if end_nal > avcc.len() {
            return Err(HwError::InvalidInput(format!(
                "truncated AVCC NAL payload: expected {nal_len} bytes at offset {offset}, only {} remaining",
                avcc.len() - offset
            )));
        }

        if nal_len > 0 {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&avcc[offset..end_nal]);
        }
        offset = end_nal;
    }

    Ok(out)
}

/// Parses an Annex-B bitstream for H.264 or HEVC, extracting parameter sets and converting all
/// picture NAL units into 4-byte big-endian length-prefixed AVCC/HVCC format.
pub fn parse_annex_b_to_avcc(codec: VideoCodec, annex_b: &[u8]) -> HwResult<ParsedAccessUnit> {
    if codec == VideoCodec::Av1 {
        return Err(HwError::Unsupported(
            "Annex-B NALU parser does not apply to AV1 OBU bitstreams".to_owned(),
        ));
    }
    let nalus = split_annex_b(annex_b);
    if nalus.is_empty() {
        return Err(HwError::InvalidInput(
            "Annex-B buffer contains no NAL units".to_owned(),
        ));
    }

    let mut vps: Option<Vec<u8>> = None;
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;
    let mut avcc_payload = Vec::with_capacity(annex_b.len());
    let mut is_keyframe = false;
    let mut is_idr = false;
    let mut vcl_nal_count = 0usize;

    for nal in nalus {
        if nal.is_empty() {
            continue;
        }
        match codec {
            VideoCodec::Hevc => {
                if nal.len() < 2 {
                    continue;
                }
                let nal_type = (nal[0] >> 1) & 0x3F;
                match nal_type {
                    32 => {
                        vps = Some(nal.to_vec());
                        continue;
                    }
                    33 => {
                        sps = Some(nal.to_vec());
                        continue;
                    }
                    34 => {
                        pps = Some(nal.to_vec());
                        continue;
                    }
                    // Access Unit Delimiter (AUD) is omitted in HVCC sample buffers.
                    35 => continue,
                    // Strict IDR pictures (`IDR_W_RADL = 19`, `IDR_N_LP = 20`).
                    19 | 20 => {
                        is_keyframe = true;
                        is_idr = true;
                    }
                    // Non-IDR IRAP random-access pictures (`BLA = 16..=18`, `CRA = 21`).
                    16..=18 | 21 => {
                        is_keyframe = true;
                    }
                    _ => {}
                }
            }
            VideoCodec::H264 => {
                let nal_type = nal[0] & 0x1F;
                match nal_type {
                    7 => {
                        sps = Some(nal.to_vec());
                        continue;
                    }
                    8 => {
                        pps = Some(nal.to_vec());
                        continue;
                    }
                    // Access Unit Delimiter (AUD) is omitted in AVCC sample buffers.
                    9 => continue,
                    5 => {
                        is_keyframe = true;
                        is_idr = true;
                    }
                    _ => {}
                }
            }
            VideoCodec::Av1 => unreachable!(),
        }

        let len_u32 = u32::try_from(nal.len())
            .map_err(|_| HwError::InvalidInput("NAL unit exceeds u32::MAX bytes".to_owned()))?;
        avcc_payload.extend_from_slice(&len_u32.to_be_bytes());
        avcc_payload.extend_from_slice(nal);
        vcl_nal_count += 1;
    }

    let parameter_sets = assemble_parameter_sets(codec, vps, sps, pps);

    Ok(ParsedAccessUnit {
        parameter_sets,
        avcc_payload,
        is_keyframe,
        is_idr,
        vcl_nal_count,
    })
}

fn assemble_parameter_sets(
    codec: VideoCodec,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
) -> Option<ParameterSets> {
    match codec {
        VideoCodec::Hevc => match (vps, sps, pps) {
            (Some(v), Some(s), Some(p)) => Some(ParameterSets {
                vps: Some(v),
                sps: s,
                pps: p,
            }),
            _ => None,
        },
        VideoCodec::H264 => match (sps, pps) {
            (Some(s), Some(p)) => Some(ParameterSets {
                vps: None,
                sps: s,
                pps: p,
            }),
            _ => None,
        },
        VideoCodec::Av1 => None,
    }
}

/// Inspects an encoded Annex-B access unit, updates `cached_ps` whenever parameter sets
/// (VPS/SPS/PPS for HEVC, SPS/PPS for H.264) are present, and guarantees that keyframes carry
/// inline Annex-B parameter sets by prepending `cached_ps` when the hardware encoder omits them.
///
/// Returns `(is_keyframe, parameter_sets)`.
pub fn ensure_annex_b_keyframe_parameter_sets(
    codec: VideoCodec,
    payload: &mut Vec<u8>,
    cached_ps: &mut Option<ParameterSets>,
    was_forced_keyframe: bool,
) -> (bool, Option<ParameterSets>) {
    if codec == VideoCodec::Av1 {
        return (was_forced_keyframe, None);
    }
    let Ok(parsed) = parse_annex_b_to_avcc(codec, payload) else {
        return (was_forced_keyframe, None);
    };

    if let Some(ps) = parsed.parameter_sets {
        *cached_ps = Some(ps.clone());
        return (parsed.is_keyframe || was_forced_keyframe, Some(ps));
    }

    let is_keyframe = parsed.is_keyframe;
    if is_keyframe && let Some(ps) = cached_ps.as_ref() {
        let mut prefixed = ps.to_annex_b();
        prefixed.extend_from_slice(payload);
        *payload = prefixed;
        return (true, Some(ps.clone()));
    }

    (is_keyframe, None)
}

/// Parses `chroma_format_idc` from a raw HEVC SPS NAL unit (NAL type 33, without Annex-B start
/// code). Returns `Some(3)` for YUV 4:4:4, `Some(1)` for YUV 4:2:0, or `None` if malformed.
pub fn hevc_sps_chroma_format_idc(sps_nalu: &[u8]) -> Option<u32> {
    if sps_nalu.len() < 4 || ((sps_nalu[0] >> 1) & 0x3F) != 33 {
        return None;
    }
    let body = &sps_nalu[2..];
    let mut rbsp = Vec::with_capacity(body.len());
    let mut i = 0usize;
    while i < body.len() {
        if i + 2 < body.len() && body[i] == 0 && body[i + 1] == 0 && body[i + 2] == 3 {
            rbsp.push(0);
            rbsp.push(0);
            i += 3;
        } else {
            rbsp.push(body[i]);
            i += 1;
        }
    }
    let mut bit_pos = 0usize;
    let read_bits = |pos: &mut usize, n: usize| -> Option<u32> {
        if n > 32 || (*pos).checked_add(n)? > rbsp.len() * 8 {
            return None;
        }
        let mut out = 0u32;
        for _ in 0..n {
            let b = (rbsp[*pos / 8] >> (7 - (*pos % 8))) & 1;
            out = (out << 1) | u32::from(b);
            *pos += 1;
        }
        Some(out)
    };
    let read_ue = |pos: &mut usize| -> Option<u32> {
        let mut zeros = 0usize;
        while read_bits(pos, 1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let tail = read_bits(pos, zeros)?;
        ((1u32 << zeros) - 1).checked_add(tail)
    };
    let _vps_id = read_bits(&mut bit_pos, 4)?;
    let max_sub_layers_minus1 = read_bits(&mut bit_pos, 3)? as usize;
    let _nesting = read_bits(&mut bit_pos, 1)?;
    // profile_tier_level(1, max_sub_layers_minus1)
    let _ = read_bits(&mut bit_pos, 8)?;
    for _ in 0..11 {
        let _ = read_bits(&mut bit_pos, 8)?;
    }
    let mut sub_prof = [false; 8];
    let mut sub_lvl = [false; 8];
    for idx in 0..max_sub_layers_minus1.min(8) {
        sub_prof[idx] = read_bits(&mut bit_pos, 1)? != 0;
        sub_lvl[idx] = read_bits(&mut bit_pos, 1)? != 0;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            let _ = read_bits(&mut bit_pos, 2)?;
        }
    }
    for idx in 0..max_sub_layers_minus1.min(8) {
        if sub_prof[idx] {
            for _ in 0..11 {
                let _ = read_bits(&mut bit_pos, 8)?;
            }
        }
        if sub_lvl[idx] {
            let _ = read_bits(&mut bit_pos, 8)?;
        }
    }
    let _sps_id = read_ue(&mut bit_pos)?;
    read_ue(&mut bit_pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_annex_b_handles_3_and_4_byte_start_codes() {
        let stream = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, // SPS (4-byte start code)
            0, 0, 1, 0x68, 0xCE, 0x3C, // PPS (3-byte start code)
            0, 0, 0, 1, 0x65, 0x88, 0x84,
            0x00, // IDR (4-byte start code, trailing zero inside NAL)
        ];
        let nalus = split_annex_b(&stream);
        assert_eq!(nalus.len(), 3);
        assert_eq!(nalus[0], &[0x67, 0x42, 0x00, 0x1E]);
        assert_eq!(nalus[1], &[0x68, 0xCE, 0x3C]);
        assert_eq!(nalus[2], &[0x65, 0x88, 0x84, 0x00]);
    }

    #[test]
    fn avcc_annex_b_roundtrip_hevc_and_h264() {
        let hevc_ps = ParameterSets {
            vps: Some(vec![0x40, 0x01, 0xAA]),
            sps: vec![0x42, 0x01, 0xBB, 0xCC],
            pps: vec![0x44, 0x01, 0xDD],
        };
        let mut hvcc = Vec::new();
        let idr_nal = [0x26, 0x01, 0x11, 0x22, 0x33]; // HEVC IDR_W_RADL (type 19: 19<<1 = 0x26)
        hvcc.extend_from_slice(&(idr_nal.len() as u32).to_be_bytes());
        hvcc.extend_from_slice(&idr_nal);

        let annex_b = avcc_to_annex_b(&hvcc, 4, Some(&hevc_ps)).expect("hvcc to annex-b");
        let parsed = parse_annex_b_to_avcc(VideoCodec::Hevc, &annex_b).expect("parse annex-b");
        assert!(parsed.is_keyframe);
        assert_eq!(parsed.vcl_nal_count, 1);
        assert_eq!(parsed.parameter_sets, Some(hevc_ps));
        assert_eq!(parsed.avcc_payload, hvcc);
    }

    #[test]
    fn avcc_rejects_truncated_payloads() {
        assert!(avcc_to_annex_b(&[0, 0, 0, 10, 0x65, 0x01], 4, None).is_err());
        assert!(avcc_to_annex_b(&[0, 0], 4, None).is_err());
        assert!(avcc_to_annex_b(&[1, 0x65], 3, None).is_err());
    }

    #[test]
    fn ensure_annex_b_keyframe_caches_and_prepends_hevc_param_sets() {
        let mut cached = None;

        // Frame 0: HEVC IDR carrying VPS + SPS + PPS -> populates cache.
        let mut f0 = vec![
            0, 0, 0, 1, 0x40, 0x01, 0xAA, // VPS (type 32)
            0, 0, 0, 1, 0x42, 0x01, 0xBB, 0xCC, // SPS (type 33)
            0, 0, 0, 1, 0x44, 0x01, 0xDD, // PPS (type 34)
            0, 0, 0, 1, 0x26, 0x01, 0x11, 0x22, // IDR_W_RADL (type 19)
        ];
        let (kf0, ps0) =
            ensure_annex_b_keyframe_parameter_sets(VideoCodec::Hevc, &mut f0, &mut cached, true);
        assert!(kf0);
        assert!(ps0.is_some());
        assert!(cached.is_some());

        // Frame 1: HEVC P-frame (type 1) -> untouched, not keyframe.
        let mut f1 = vec![0, 0, 0, 1, 0x02, 0x01, 0x99];
        let orig_f1 = f1.clone();
        let (kf1, ps1) =
            ensure_annex_b_keyframe_parameter_sets(VideoCodec::Hevc, &mut f1, &mut cached, false);
        assert!(!kf1);
        assert!(ps1.is_none());
        assert_eq!(f1, orig_f1);

        // Frame 2: Subsequent HEVC IDR emitted WITHOUT VPS/SPS/PPS -> prepended automatically.
        let mut f2 = vec![0, 0, 0, 1, 0x26, 0x01, 0x33, 0x44];
        let (kf2, ps2) =
            ensure_annex_b_keyframe_parameter_sets(VideoCodec::Hevc, &mut f2, &mut cached, true);
        assert!(kf2);
        assert_eq!(ps2, ps0);
        let reparsed = parse_annex_b_to_avcc(VideoCodec::Hevc, &f2).expect("reparsed hevc idr");
        assert!(reparsed.is_keyframe);
        assert!(reparsed.is_idr);
        assert_eq!(reparsed.parameter_sets, ps0);
        assert_eq!(reparsed.vcl_nal_count, 1);
    }

    #[test]
    fn strict_idr_distinguishes_h264_and_hevc_idr_from_bla_and_cra() {
        // H.264 IDR (type 5) vs non-IDR P-slice (type 1).
        let h264_idr = [0u8, 0, 0, 1, 0x65, 0x88];
        let h264_p = [0u8, 0, 0, 1, 0x41, 0x9A];
        assert!(annex_b_has_strict_idr(VideoCodec::H264, &h264_idr));
        assert!(!annex_b_has_strict_idr(VideoCodec::H264, &h264_p));
        let p_h264 = parse_annex_b_to_avcc(VideoCodec::H264, &h264_idr).expect("h264 idr");
        assert!(p_h264.is_keyframe && p_h264.is_idr);

        // HEVC strict IDR: IDR_W_RADL (19) and IDR_N_LP (20).
        for idr_type in [19u8, 20] {
            let au = [0u8, 0, 0, 1, idr_type << 1, 0x01, 0x55];
            assert!(annex_b_has_strict_idr(VideoCodec::Hevc, &au));
            let parsed = parse_annex_b_to_avcc(VideoCodec::Hevc, &au).expect("hevc idr");
            assert!(parsed.is_keyframe && parsed.is_idr);
        }

        // HEVC BLA (16..=18) and CRA (21) are random-access IRAPs, NOT strict IDRs.
        for irap_type in [16u8, 17, 18, 21] {
            let au = [0u8, 0, 0, 1, irap_type << 1, 0x01, 0x66];
            assert!(
                !annex_b_has_strict_idr(VideoCodec::Hevc, &au),
                "HEVC NAL type {irap_type} must not satisfy strict IDR"
            );
            let parsed = parse_annex_b_to_avcc(VideoCodec::Hevc, &au).expect("hevc irap");
            assert!(parsed.is_keyframe);
            assert!(!parsed.is_idr);
        }
    }
}
