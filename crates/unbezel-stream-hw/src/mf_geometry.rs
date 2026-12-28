//! Cross-platform Media Foundation video output geometry & aperture crop resolution.
//!
//! Hardware HEVC/H.264 decoders frequently align coded buffers to CTU/macroblock boundaries
//! (for example `3342×2160` -> `3344×2160` or `3360×2160`, `1920×1080` -> `1920×1088`,
//! `3024×1964` -> `3024×1968`) and carry the visible rectangle in `MF_MT_MINIMUM_DISPLAY_APERTURE`
//! or `MF_MT_GEOMETRIC_APERTURE` (`MFVideoArea`, 16 bytes little-endian).

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

/// Visible crop rectangle parsed from a Windows Media Foundation `MFVideoArea` blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MfVideoAperture {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// Resolved coded buffer dimensions and visible crop rectangle for a decoded video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MfOutputGeometry {
    pub(crate) coded_width: u32,
    pub(crate) coded_height: u32,
    pub(crate) crop_x: u32,
    pub(crate) crop_y: u32,
    pub(crate) display_width: u32,
    pub(crate) display_height: u32,
}

impl MfOutputGeometry {
    /// Constructs an uncropped geometry where coded and display dimensions match exactly.
    pub(crate) const fn uncropped(width: u32, height: u32) -> Self {
        Self {
            coded_width: width,
            coded_height: height,
            crop_x: 0,
            crop_y: 0,
            display_width: width,
            display_height: height,
        }
    }
}

/// Parses a 16-byte little-endian `MFVideoArea` attribute blob (`OffsetX`, `OffsetY`, `SIZE`).
///
/// Layout (`mfobjects.h`):
/// - `bytes[0..2]`: `OffsetX.fract` (`u16`)
/// - `bytes[2..4]`: `OffsetX.value` (`i16`)
/// - `bytes[4..6]`: `OffsetY.fract` (`u16`)
/// - `bytes[6..8]`: `OffsetY.value` (`i16`)
/// - `bytes[8..12]`: `Area.cx` (`i32`)
/// - `bytes[12..16]`: `Area.cy` (`i32`)
pub(crate) fn parse_mf_video_area(bytes: &[u8]) -> Option<MfVideoAperture> {
    if bytes.len() < 16 {
        return None;
    }
    let ox = i16::from_le_bytes([bytes[2], bytes[3]]);
    let oy = i16::from_le_bytes([bytes[6], bytes[7]]);
    let cx = i32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let cy = i32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    if ox < 0 || oy < 0 || cx < 16 || cy < 16 {
        return None;
    }
    Some(MfVideoAperture {
        x: ox as u32,
        y: oy as u32,
        width: cx as u32,
        height: cy as u32,
    })
}

/// Resolves the exact visible crop rectangle from Media Foundation coded frame size, optional
/// display/geometric aperture attributes, and the stream's negotiated display dimensions.
///
/// Precedence:
/// 1. Explicit `MF_MT_MINIMUM_DISPLAY_APERTURE` or `MF_MT_GEOMETRIC_APERTURE` that fits inside
///    `coded_w × coded_h` and strictly crops the coded buffer.
/// 2. When a driver omits aperture blobs (or sets them equal to the uncropped coded size) and the
///    coded dimensions are simply CTU/macroblock-padded (`0 < delta < 64` px) above the negotiated
///    `requested_w × requested_h`, clamp the visible crop back to `(0, 0, requested_w, requested_h)`.
/// 3. Otherwise emit the full coded rectangle `(0, 0, coded_w, coded_h)`.
pub(crate) fn resolve_mf_output_geometry(
    coded_w: u32,
    coded_h: u32,
    min_aperture: Option<MfVideoAperture>,
    geom_aperture: Option<MfVideoAperture>,
    requested_w: u32,
    requested_h: u32,
) -> MfOutputGeometry {
    let (cw, ch) = if coded_w >= 16 && coded_h >= 16 {
        (coded_w, coded_h)
    } else {
        (requested_w, requested_h)
    };

    let fits = |ap: MfVideoAperture| -> bool {
        ap.width >= 16
            && ap.height >= 16
            && ap.x.saturating_add(ap.width) <= cw
            && ap.y.saturating_add(ap.height) <= ch
    };
    let strictly_crops =
        |ap: MfVideoAperture| -> bool { ap.x > 0 || ap.y > 0 || ap.width < cw || ap.height < ch };

    for cand in [min_aperture, geom_aperture].into_iter().flatten() {
        if fits(cand) && strictly_crops(cand) {
            return MfOutputGeometry {
                coded_width: cw,
                coded_height: ch,
                crop_x: cand.x,
                crop_y: cand.y,
                display_width: cand.width,
                display_height: cand.height,
            };
        }
    }

    if requested_w >= 16
        && requested_h >= 16
        && cw >= requested_w
        && ch >= requested_h
        && cw - requested_w < 64
        && ch - requested_h < 64
    {
        return MfOutputGeometry {
            coded_width: cw,
            coded_height: ch,
            crop_x: 0,
            crop_y: 0,
            display_width: requested_w,
            display_height: requested_h,
        };
    }

    MfOutputGeometry::uncropped(cw, ch)
}

/// Canonical monitor sort key matching `unbezel_platform::DesktopGeometry::from_native`:
/// primary display at `(0, 0)` first, then ascending `(left, top)`.
pub(crate) const fn canonical_monitor_sort_key(left: i32, top: i32) -> (bool, i32, i32) {
    ((left != 0) || (top != 0), left, top)
}

/// Maps a logical `display_index` (ordered per `DesktopGeometry::from_native`) to the raw DXGI
/// enumeration index given each output's `(DesktopCoordinates.left, DesktopCoordinates.top)`.
///
/// Falls back to the canonical primary output (index 0 after sorting) if `display_index` exceeds
/// the enumerated output count, or `None` when `coords` is empty.
pub(crate) fn select_canonical_output_index(
    coords: &[(i32, i32)],
    display_index: u32,
) -> Option<usize> {
    if coords.is_empty() {
        return None;
    }
    let mut order: Vec<(usize, (bool, i32, i32))> = coords
        .iter()
        .enumerate()
        .map(|(idx, &(left, top))| (idx, canonical_monitor_sort_key(left, top)))
        .collect();
    order.sort_by_key(|&(idx, key)| (key, idx));
    let target = (display_index as usize).min(order.len() - 1);
    Some(order[target].0)
}

/// Converts raw Win32 `GetCursorInfo().ptScreenPos` coordinates into stream pixel coordinates for
/// a display whose origin (`origin_x`, `origin_y`) is normalized relative to the virtual desktop
/// upper-left `(virt_x, virt_y)` (`SM_XVIRTUALSCREEN`, `SM_YVIRTUALSCREEN`).
///
/// Returns `(stream_x, stream_y, on_display)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn map_win_cursor_to_stream(
    screen_x: i32,
    screen_y: i32,
    virt_x: i32,
    virt_y: i32,
    origin_x: f32,
    origin_y: f32,
    logical_w: u32,
    logical_h: u32,
    stream_w: u32,
    stream_h: u32,
) -> (i32, i32, bool) {
    let lw = logical_w.max(1) as f32;
    let lh = logical_h.max(1) as f32;
    let rel_x = (screen_x.saturating_sub(virt_x) as f32) - origin_x;
    let rel_y = (screen_y.saturating_sub(virt_y) as f32) - origin_y;
    let on_display = rel_x >= 0.0 && rel_x <= lw && rel_y >= 0.0 && rel_y <= lh;
    let sx = ((rel_x / lw).clamp(0.0, 1.0) * (stream_w.saturating_sub(1) as f32)).round() as i32;
    let sy = ((rel_y / lh).clamp(0.0, 1.0) * (stream_h.saturating_sub(1) as f32)).round() as i32;
    (sx, sy, on_display)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_mf_video_area(ox: i16, oy: i16, cx: i32, cy: i32) -> [u8; 16] {
        let mut buf = [0u8; 16];
        buf[2..4].copy_from_slice(&ox.to_le_bytes());
        buf[6..8].copy_from_slice(&oy.to_le_bytes());
        buf[8..12].copy_from_slice(&cx.to_le_bytes());
        buf[12..16].copy_from_slice(&cy.to_le_bytes());
        buf
    }

    #[test]
    fn parse_mf_video_area_decodes_valid_and_rejects_invalid_blobs() {
        let valid = encode_mf_video_area(0, 0, 3342, 2160);
        assert_eq!(
            parse_mf_video_area(&valid),
            Some(MfVideoAperture {
                x: 0,
                y: 0,
                width: 3342,
                height: 2160,
            })
        );

        let offset = encode_mf_video_area(4, 2, 1920, 1080);
        assert_eq!(
            parse_mf_video_area(&offset),
            Some(MfVideoAperture {
                x: 4,
                y: 2,
                width: 1920,
                height: 1080,
            })
        );

        assert_eq!(parse_mf_video_area(&valid[..15]), None);
        assert_eq!(parse_mf_video_area(&encode_mf_video_area(-2, 0, 1920, 1080)), None);
        assert_eq!(parse_mf_video_area(&encode_mf_video_area(0, -1, 1920, 1080)), None);
        assert_eq!(parse_mf_video_area(&encode_mf_video_area(0, 0, 0, 1080)), None);
        assert_eq!(parse_mf_video_area(&encode_mf_video_area(0, 0, 1920, 8)), None);
    }

    #[test]
    fn resolve_macbook_3342x2160_and_1080p_apertures_accurately() {
        // MacBook Pro 16" (1728x1117@2x capped to 2160p -> 3342x2160) coded as 3344x2160 with SPS crop.
        let g = resolve_mf_output_geometry(
            3344,
            2160,
            Some(MfVideoAperture {
                x: 0,
                y: 0,
                width: 3342,
                height: 2160,
            }),
            None,
            3342,
            2160,
        );
        assert_eq!(
            g,
            MfOutputGeometry {
                coded_width: 3344,
                coded_height: 2160,
                crop_x: 0,
                crop_y: 0,
                display_width: 3342,
                display_height: 2160,
            }
        );

        // Driver omits aperture blob on 3360x2160 CTU-aligned coded frame: falls back to 3342x2160.
        let g_no_ap = resolve_mf_output_geometry(3360, 2160, None, None, 3342, 2160);
        assert_eq!(g_no_ap.coded_width, 3360);
        assert_eq!(g_no_ap.display_width, 3342);
        assert_eq!(g_no_ap.display_height, 2160);

        // Driver populates uncropped coded size into aperture: still clamps CTU padding to 3342x2160.
        let g_uncropped_ap = resolve_mf_output_geometry(
            3360,
            2160,
            Some(MfVideoAperture {
                x: 0,
                y: 0,
                width: 3360,
                height: 2160,
            }),
            None,
            3342,
            2160,
        );
        assert_eq!(g_uncropped_ap.display_width, 3342);
        assert_eq!(g_uncropped_ap.display_height, 2160);

        // 1920x1080 coded as 1920x1088 with geometric aperture only.
        let g_1080 = resolve_mf_output_geometry(
            1920,
            1088,
            None,
            Some(MfVideoAperture {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }),
            1920,
            1080,
        );
        assert_eq!(g_1080.coded_height, 1088);
        assert_eq!(g_1080.display_height, 1080);

        // Real dynamic resolution change (>= 64 px delta) is NOT clamped back to old requested size.
        let g_res_change = resolve_mf_output_geometry(1920, 1080, None, None, 1280, 720);
        assert_eq!(g_res_change.display_width, 1920);
        assert_eq!(g_res_change.display_height, 1080);

        // Non-zero top/left crop inside coded surface is preserved verbatim.
        let g_offset = resolve_mf_output_geometry(
            1924,
            1088,
            Some(MfVideoAperture {
                x: 2,
                y: 4,
                width: 1920,
                height: 1080,
            }),
            None,
            1920,
            1080,
        );
        assert_eq!(g_offset.crop_x, 2);
        assert_eq!(g_offset.crop_y, 4);
        assert_eq!(g_offset.display_width, 1920);
        assert_eq!(g_offset.display_height, 1080);
    }

    #[test]
    fn select_canonical_output_index_aligns_dxgi_ports_with_desktop_geometry() {
        // Secondary right monitor plugged into GPU port 0 (`2560, 0`), primary on GPU port 1 (`0, 0`).
        let coords = [(2560, 0), (0, 0)];
        assert_eq!(select_canonical_output_index(&coords, 0), Some(1));
        assert_eq!(select_canonical_output_index(&coords, 1), Some(0));
        // Out-of-range clamps cleanly to last canonical output.
        assert_eq!(select_canonical_output_index(&coords, 9), Some(0));

        // Left negative monitor on port 0 (`-2560, 0`), right on port 1 (`2560, 0`), primary on port 2 (`0, 0`).
        let triple = [(-2560, 0), (2560, 0), (0, 0)];
        assert_eq!(select_canonical_output_index(&triple, 0), Some(2));
        assert_eq!(select_canonical_output_index(&triple, 1), Some(0));
        assert_eq!(select_canonical_output_index(&triple, 2), Some(1));
        assert_eq!(select_canonical_output_index(&[], 0), None);
    }

    #[test]
    fn map_win_cursor_to_stream_handles_negative_virtual_desktop_origin() {
        // Layout: Left secondary at (-2560, 0), Primary at (0, 0) => SM_XVIRTUALSCREEN = -2560.
        // DesktopGeometry normalized origins: Primary = (2560, 0), Left secondary = (0, 0).
        let (sx_prim, sy_prim, on_prim) =
            map_win_cursor_to_stream(1280, 720, -2560, 0, 2560.0, 0.0, 2560, 1440, 1920, 1080);
        assert!(on_prim);
        assert!((sx_prim - 960).abs() <= 1);
        assert!((sy_prim - 540).abs() <= 1);

        // Cursor on left monitor (-1280, 720) must be hidden on Primary, visible at center on Left.
        let (_, _, on_prim_when_left) =
            map_win_cursor_to_stream(-1280, 720, -2560, 0, 2560.0, 0.0, 2560, 1440, 1920, 1080);
        assert!(!on_prim_when_left);
        let (sx_left, sy_left, on_left) =
            map_win_cursor_to_stream(-1280, 720, -2560, 0, 0.0, 0.0, 2560, 1440, 1920, 1080);
        assert!(on_left);
        assert!((sx_left - 960).abs() <= 1);
        assert!((sy_left - 540).abs() <= 1);
    }
}
