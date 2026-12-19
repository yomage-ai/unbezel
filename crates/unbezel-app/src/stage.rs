//! Interactive multi-device spatial layout canvas rendered natively with `cpui::Ui::canvas`.
//!
//! Displays the local screen and all connected remote screens scaled proportionally by physical
//! millimeters, highlights active shared crossing seams in glowing Unbezel cobalt, supports
//! click-to-select, double-click-to-focus, and smooth drag-to-reposition with edge snapping.

use cpui::{
    Color, ColorStop, CursorIcon, FillRule, Font, GradientShape, IconName, Path, Rect, Sizing, Ui,
};
use unbezel_proto::PeerRelation;
use unbezel_runtime::{SEAM_EPSILON_MM, screens_can_cross};

use crate::{brand_ink, device_icon, state::AppSnapshot, truncate_to_width};

#[derive(Debug, Default)]
pub(crate) struct StageDragState {
    pub(crate) dragging_peer_id: Option<String>,
    pub(crate) grab_offset_mm: (f32, f32),
    pub(crate) live_origin_mm: (f32, f32),
    pub(crate) moved: bool,
    pub(crate) last_scale: f32,
    pub(crate) last_origin_px: (f32, f32),
    pub(crate) was_pressed: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum StageAction {
    SelectPeer(String),
    FocusDevice(String),
    CommitPosition {
        device_id: String,
        origin_x_mm: f32,
        origin_y_mm: f32,
    },
}

struct ScreenBox {
    id: String,
    title: String,
    icon: IconName,
    is_local: bool,
    is_focused: bool,
    is_selected: bool,
    accepts_crossing: bool,
    no_cross_label: &'static str,
    origin_mm: (f32, f32),
    size_mm: (f32, f32),
}

impl ScreenBox {
    fn rect_px(&self, scale: f32, origin_px: (f32, f32)) -> Rect {
        Rect::new(
            origin_px.0 + self.origin_mm.0 * scale,
            origin_px.1 + self.origin_mm.1 * scale,
            (self.size_mm.0 * scale).max(66.0),
            (self.size_mm.1 * scale).max(46.0),
        )
    }
}

/// Renders the interactive spatial stage canvas and returns any user action triggered this frame.
#[allow(clippy::too_many_lines)]
pub(crate) fn render_spatial_stage(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    selected_peer_id: Option<&str>,
    drag: &mut StageDragState,
) -> Option<StageAction> {
    let local_spec = snap.local_device.as_ref().map(|d| d.display);
    let local_w_mm = local_spec
        .filter(|d| d.physical_width_mm > 1.0)
        .map_or(310.0, |d| d.physical_width_mm);
    let local_h_mm = local_spec
        .filter(|d| d.physical_height_mm > 1.0)
        .map_or(195.0, |d| d.physical_height_mm);
    let mut boxes = Vec::with_capacity(1 + snap.connected_peers.len());
    boxes.push(ScreenBox {
        id: snap.local_id().to_owned(),
        title: snap.local_id().to_owned(),
        icon: snap
            .local_device
            .as_ref()
            .map_or(IconName::Laptop, |d| device_icon(d.platform)),
        is_local: true,
        is_focused: snap.active_focus == snap.local_id() || snap.connected_peers.is_empty(),
        is_selected: false,
        accepts_crossing: true,
        no_cross_label: "",
        origin_mm: (0.0, 0.0),
        size_mm: (local_w_mm, local_h_mm),
    });

    for peer in &snap.connected_peers {
        let id = peer.device.id.as_str().to_owned();
        let origin_mm = if drag.dragging_peer_id.as_deref() == Some(id.as_str()) {
            drag.live_origin_mm
        } else {
            (peer.origin_x_mm, peer.origin_y_mm)
        };
        let w_mm = if peer.device.display.physical_width_mm > 1.0 {
            peer.device.display.physical_width_mm
        } else {
            72.0
        };
        let h_mm = if peer.device.display.physical_height_mm > 1.0 {
            peer.device.display.physical_height_mm
        } else {
            54.0
        };
        let accepts_crossing = peer.device.role.accepts_edge_crossing();
        let no_cross_label = if snap.peer_relation(&id) == PeerRelation::CircleMember {
            "仅共享茶几"
        } else {
            "不支持跨屏"
        };
        boxes.push(ScreenBox {
            title: id.clone(),
            icon: device_icon(peer.device.platform),
            is_local: false,
            is_focused: snap.active_focus == id,
            is_selected: selected_peer_id == Some(id.as_str()),
            accepts_crossing,
            no_cross_label,
            id,
            origin_mm,
            size_mm: (w_mm, h_mm),
        });
    }

    // Compute world bounds for auto-fit centering (stabilized while dragging so canvas doesn't jump).
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (0.0_f32, 0.0_f32, local_w_mm, local_h_mm);
    for b in &boxes {
        min_x = min_x.min(b.origin_mm.0);
        min_y = min_y.min(b.origin_mm.1);
        max_x = max_x.max(b.origin_mm.0 + b.size_mm.0);
        max_y = max_y.max(b.origin_mm.1 + b.size_mm.1);
    }
    let world_w = (max_x - min_x).max(local_w_mm * 2.0);
    let world_h = (max_y - min_y).max(local_h_mm * 1.4);

    let stage_h = (ui.window_size().1 * 0.42).clamp(252.0, 430.0);
    let pointer_abs = ui.pointer();
    let is_dragging = drag.dragging_peer_id.is_some();
    let fixed_scale = drag.last_scale;
    let fixed_origin = drag.last_origin_px;

    let mut computed_scale = fixed_scale;
    let mut computed_origin = fixed_origin;

    let resp = ui
        .canvas(Sizing::FILL, stage_h)
        .rounded(12)
        .track_pointer()
        .paint(|p| {
            let (w, h) = p.size();
            if w <= 1.0 || h <= 1.0 {
                return;
            }
            p.opaque();

            let theme = *p.theme();
            p.rounded(Rect::new(0.0, 0.0, w, h), 16.0, theme.background);
            let dot_color = theme.muted_foreground.alpha(0.20);
            let step = 24.0;
            let mut gy = 18.0;
            while gy < h - 8.0 {
                let mut gx = 18.0;
                while gx < w - 8.0 {
                    p.rect(Rect::new(gx, gy, 1.5, 1.5), dot_color);
                    gx += step;
                }
                gy += step;
            }

            let pad = 42.0;
            let (scale, origin_px) = if is_dragging && fixed_scale > 0.01 {
                (fixed_scale, fixed_origin)
            } else {
                let sx = ((w - pad * 2.0) / world_w).max(0.05);
                let sy = ((h - pad * 2.0) / world_h).max(0.05);
                let s = sx.min(sy).min(0.92);
                let cx = (w - (max_x - min_x) * s) * 0.5 - min_x * s;
                let cy = (h - (max_y - min_y) * s) * 0.5 - min_y * s;
                (s, (cx, cy))
            };
            computed_scale = scale;
            computed_origin = origin_px;

            // Precompute rects and physical-mm reachability from local screen (matching engine SEAM_EPSILON_MM)
            let rects: Vec<Rect> = boxes.iter().map(|b| b.rect_px(scale, origin_px)).collect();
            let reachable = compute_reachable_screens(&boxes);
            let has_detached_peer = boxes
                .iter()
                .enumerate()
                .any(|(i, b)| !b.is_local && b.accepts_crossing && !reachable[i]);

            // Draw each screen box
            for (i, b) in boxes.iter().enumerate() {
                let r = rects[i];
                let is_detached = !b.is_local && b.accepts_crossing && !reachable[i];
                paint_screen(p, b, r, is_detached);
            }

            // Glowing blue crossing seams between physically touching interactive screens
            for i in 0..boxes.len() {
                if !boxes[i].accepts_crossing {
                    continue;
                }
                for j in (i + 1)..boxes.len() {
                    if !boxes[j].accepts_crossing {
                        continue;
                    }
                    if boxes_touch_mm(&boxes[i], &boxes[j]) {
                        draw_touching_seam(p, &boxes[i], &boxes[j], rects[i], rects[j]);
                    }
                }
            }

            let (hint, ink) = if is_dragging {
                ("靠近屏幕边缘自动吸附，松开生效", brand_ink(&theme))
            } else if has_detached_peer {
                (
                    "屏幕未贴合，拖至边缘出现蓝线即可跨屏",
                    if theme.is_dark() {
                        Color::hex(0xFFC96F)
                    } else {
                        Color::hex(0x995700)
                    },
                )
            } else {
                ("拖动屏幕调整位置 · 双击切换键鼠", theme.muted_foreground)
            };
            let font = Font::ui(12.0);
            p.text(
                font,
                (w - p.measure(font, hint) - 18.0, h - 29.0),
                hint,
                ink,
            );
        });

    if computed_scale > 0.01 {
        drag.last_scale = computed_scale;
        drag.last_origin_px = computed_origin;
    }

    let canvas_rect = resp.rect();
    let local_ptr = pointer_abs.map(|(px, py)| (px - canvas_rect.x, py - canvas_rect.y));

    // Cursor feedback
    if drag.dragging_peer_id.is_some() {
        ui.set_cursor(CursorIcon::Grabbing);
    } else if resp.hovered()
        && let Some((lx, ly)) = local_ptr
        && hit_box(&boxes, drag.last_scale, drag.last_origin_px, lx, ly)
            .is_some_and(|b| !b.is_local)
    {
        ui.set_cursor(CursorIcon::Grab);
    }

    // Handle press start, drag move, release, and double click
    let mut action: Option<StageAction> = None;

    if resp.double_clicked()
        && let Some((lx, ly)) = local_ptr
        && let Some(hit) = hit_box(&boxes, drag.last_scale, drag.last_origin_px, lx, ly)
    {
        drag.dragging_peer_id = None;
        drag.was_pressed = false;
        return Some(StageAction::FocusDevice(hit.id.clone()));
    }

    let pressed_now = resp.pressed();
    if pressed_now && !drag.was_pressed {
        if let Some((lx, ly)) = local_ptr
            && let Some(hit) = hit_box(&boxes, drag.last_scale, drag.last_origin_px, lx, ly)
            && !hit.is_local
            && drag.last_scale > 0.01
        {
            let ptr_x_mm = (lx - drag.last_origin_px.0) / drag.last_scale;
            let ptr_y_mm = (ly - drag.last_origin_px.1) / drag.last_scale;
            drag.dragging_peer_id = Some(hit.id.clone());
            drag.grab_offset_mm = (ptr_x_mm - hit.origin_mm.0, ptr_y_mm - hit.origin_mm.1);
            drag.live_origin_mm = hit.origin_mm;
            drag.moved = false;
            action = Some(StageAction::SelectPeer(hit.id.clone()));
        }
    } else if pressed_now
        && let Some(ref peer_id) = drag.dragging_peer_id
        && let Some((lx, ly)) = local_ptr
        && drag.last_scale > 0.01
    {
        let raw_x = (lx - drag.last_origin_px.0) / drag.last_scale - drag.grab_offset_mm.0;
        let raw_y = (ly - drag.last_origin_px.1) / drag.last_scale - drag.grab_offset_mm.1;
        let peer_size = boxes
            .iter()
            .find(|b| b.id == *peer_id)
            .map_or((240.0, 150.0), |b| b.size_mm);
        let anchors: Vec<((f32, f32), (f32, f32))> = boxes
            .iter()
            .filter(|b| b.id != *peer_id && b.accepts_crossing)
            .map(|b| (b.origin_mm, b.size_mm))
            .collect();
        let snapped = snap_to_other_edges(raw_x, raw_y, peer_size, &anchors);
        if (snapped.0 - drag.live_origin_mm.0).abs() > 0.5
            || (snapped.1 - drag.live_origin_mm.1).abs() > 0.5
        {
            drag.moved = true;
            drag.live_origin_mm = snapped;
        }
    } else if (!pressed_now || resp.released())
        && let Some(peer_id) = drag.dragging_peer_id.take()
        && drag.moved
    {
        action = Some(StageAction::CommitPosition {
            device_id: peer_id,
            origin_x_mm: drag.live_origin_mm.0,
            origin_y_mm: drag.live_origin_mm.1,
        });
    }

    drag.was_pressed = pressed_now;
    action
}

fn paint_selected_wallpaper(p: &mut cpui::Painter<'_>, r: Rect) {
    p.fill_gradient(
        r,
        11.5,
        GradientShape::Linear(135.0),
        &[
            ColorStop::new(Color::hex(0x547BFF), 0.0),
            ColorStop::new(Color::hex(0x284EF5), 0.64),
            ColorStop::new(Color::hex(0x203AC5), 1.0),
        ],
    );
    // Two translucent curves echo the brand artwork, inside the screen silhouette.
    for offset in [0.0, 0.11] {
        let mut wave = Path::new();
        wave.move_to(r.x, r.y + r.h * (0.61 + offset))
            .cubic_to(
                r.x + r.w * 0.38,
                r.y + r.h * (1.23 + offset),
                r.x + r.w * 0.54,
                r.y + r.h * (0.1 + offset),
                r.x + r.w,
                r.y + r.h * (0.38 + offset),
            )
            .line_to(r.x + r.w, r.y + r.h * (0.52 + offset))
            .cubic_to(
                r.x + r.w * 0.51,
                r.y + r.h * (0.19 + offset),
                r.x + r.w * 0.38,
                r.y + r.h * (1.39 + offset),
                r.x,
                r.y + r.h * (0.72 + offset),
            )
            .close();
        p.fill_path(&wave, FillRule::NonZero, Color::hex(0xFFFFFF).alpha(0.065));
    }
}

fn paint_screen(p: &mut cpui::Painter<'_>, b: &ScreenBox, r: Rect, detached: bool) {
    let theme = *p.theme();
    let border = if detached {
        theme.warning
    } else if b.is_selected {
        theme.accent
    } else {
        theme.border_strong
    };
    let white = Color::hex(0xFFFFFF);
    let ink = if b.is_selected {
        white
    } else {
        theme.foreground
    };
    for (spread, opacity) in [(5.0, 0.025), (2.5, 0.045)] {
        p.rounded(
            Rect::new(
                r.x - spread,
                r.y + 4.0 - spread,
                r.w + spread * 2.0,
                r.h + spread * 2.0,
            ),
            12.0 + spread,
            Color::hex(0x152B67).alpha(opacity),
        );
    }
    p.rounded(
        Rect::new(r.x - 1.5, r.y - 1.5, r.w + 3.0, r.h + 3.0),
        13.0,
        border,
    );
    if b.is_selected {
        paint_selected_wallpaper(p, r);
    } else {
        p.rounded(r, 11.5, theme.surface);
    }
    let (cx, cy) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
    let large = r.w >= 104.0 && r.h >= 84.0;
    if large {
        p.icon(
            b.icon,
            Rect::new(cx - 15.0, cy - 27.0, 30.0, 30.0),
            if b.is_selected {
                white
            } else {
                brand_ink(&theme)
            },
        );
    }
    let font = Font::ui(if large { 14.0 } else { 11.0 }).bold();
    let title = truncate_to_width(p, font, &b.title, r.w - 14.0);
    p.text(
        font,
        (
            cx - p.measure(font, &title) / 2.0,
            cy + if large { 8.0 } else { -7.0 },
        ),
        title,
        ink,
    );
    if b.is_focused {
        p.rounded(
            Rect::new(r.x + 9.0, r.y + 9.0, 7.0, 7.0),
            3.5,
            Color::hex(0x1BB581),
        );
    }
    if !b.accepts_crossing && r.h >= 104.0 && r.w >= 90.0 {
        let font = Font::ui(11.0);
        p.text(
            font,
            (
                cx - p.measure(font, b.no_cross_label) / 2.0,
                r.y + r.h - 20.0,
            ),
            b.no_cross_label,
            ink,
        );
    }
}

fn hit_box(
    boxes: &[ScreenBox],
    scale: f32,
    origin_px: (f32, f32),
    lx: f32,
    ly: f32,
) -> Option<&ScreenBox> {
    if scale <= 0.01 {
        return None;
    }
    boxes.iter().rev().find(|b| {
        let r = b.rect_px(scale, origin_px);
        lx >= r.x && lx <= r.x + r.w && ly >= r.y && ly <= r.y + r.h
    })
}

type ScreenAnchor = ((f32, f32), (f32, f32));

fn snap_to_other_edges(
    mut x: f32,
    mut y: f32,
    peer_size: (f32, f32),
    anchors: &[ScreenAnchor],
) -> (f32, f32) {
    let snap_thresh = 24.0;
    let (pw, ph) = peer_size;

    let mut best_dx = snap_thresh;
    let mut best_x = x;
    let mut best_dy = snap_thresh;
    let mut best_y = y;

    for &((ax, ay), (aw, ah)) in anchors {
        for cand_x in [ax + aw, ax - pw, ax, ax + aw - pw] {
            let d = (x - cand_x).abs();
            if d < best_dx {
                best_dx = d;
                best_x = cand_x;
            }
        }
        for cand_y in [ay + ah, ay - ph, ay, ay + ah - ph, ay + (ah - ph) * 0.5] {
            let d = (y - cand_y).abs();
            if d < best_dy {
                best_dy = d;
                best_y = cand_y;
            }
        }
    }
    x = best_x;
    y = best_y;

    (x.round(), y.round())
}

fn boxes_touch_mm(a: &ScreenBox, b: &ScreenBox) -> bool {
    screens_can_cross(a.origin_mm, a.size_mm, b.origin_mm, b.size_mm)
}

fn compute_reachable_screens(boxes: &[ScreenBox]) -> Vec<bool> {
    let mut visited = vec![false; boxes.len()];
    if boxes.is_empty() {
        return visited;
    }
    visited[0] = true;
    let mut queue = vec![0usize];
    while let Some(cur) = queue.pop() {
        for next in 0..boxes.len() {
            if visited[next] || !boxes[next].accepts_crossing {
                continue;
            }
            if boxes_touch_mm(&boxes[cur], &boxes[next]) {
                visited[next] = true;
                queue.push(next);
            }
        }
    }
    visited
}

fn draw_touching_seam(p: &mut cpui::Painter<'_>, ba: &ScreenBox, bb: &ScreenBox, a: Rect, b: Rect) {
    let glow = Color::hex(0x284EF5);
    let halo = Color::hex(0x74C2FF).alpha(0.48);
    let mut seam = |from: (f32, f32), to: (f32, f32)| {
        p.line(from, to, 7.0, halo);
        p.line(from, to, 3.0, glow);
        let (mx, my) = (from.0.midpoint(to.0), from.1.midpoint(to.1));
        if (from.0 - to.0).abs() + (from.1 - to.1).abs() > 40.0 {
            p.rounded(Rect::new(mx - 10.0, my - 10.0, 20.0, 20.0), 10.0, glow);
            let vertical = (from.0 - to.0).abs() < 1.0;
            let point = |a: f32, b: f32| {
                if vertical {
                    (mx + a, my + b)
                } else {
                    (mx + b, my + a)
                }
            };
            let white = Color::hex(0xFFFFFF);
            p.line(point(-5.0, 0.0), point(5.0, 0.0), 1.5, white);
            for sign in [-1.0, 1.0] {
                for offset in [-3.0, 3.0] {
                    p.line(
                        point(sign * 5.0, 0.0),
                        point(sign * 2.0, offset),
                        1.5,
                        white,
                    );
                }
            }
        }
    };

    let (ax0, ay0) = ba.origin_mm;
    let (ax1, ay1) = (ax0 + ba.size_mm.0, ay0 + ba.size_mm.1);
    let (bx0, by0) = bb.origin_mm;
    let (bx1, by1) = (bx0 + bb.size_mm.0, by0 + bb.size_mm.1);

    // Peer on right of A
    if (bx0 - ax1).abs() <= SEAM_EPSILON_MM {
        let y0 = a.y.max(b.y) + 4.0;
        let y1 = (a.y + a.h).min(b.y + b.h) - 4.0;
        if y1 > y0 {
            let x = a.x + a.w;
            seam((x, y0), (x, y1));
        }
    }
    // Peer on left of A
    if (bx1 - ax0).abs() <= SEAM_EPSILON_MM {
        let y0 = a.y.max(b.y) + 4.0;
        let y1 = (a.y + a.h).min(b.y + b.h) - 4.0;
        if y1 > y0 {
            let x = a.x;
            seam((x, y0), (x, y1));
        }
    }
    // Peer below A
    if (by0 - ay1).abs() <= SEAM_EPSILON_MM {
        let x0 = a.x.max(b.x) + 4.0;
        let x1 = (a.x + a.w).min(b.x + b.w) - 4.0;
        if x1 > x0 {
            let y = a.y + a.h;
            seam((x0, y), (x1, y));
        }
    }
    // Peer above A
    if (by1 - ay0).abs() <= SEAM_EPSILON_MM {
        let x0 = a.x.max(b.x) + 4.0;
        let x1 = (a.x + a.w).min(b.x + b.w) - 4.0;
        if x1 > x0 {
            let y = a.y;
            seam((x0, y), (x1, y));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_box(id: &str, origin: (f32, f32), size: (f32, f32), accepts_crossing: bool) -> ScreenBox {
        ScreenBox {
            id: id.to_owned(),
            title: id.to_owned(),
            icon: IconName::Monitor,
            is_local: id == "local",
            is_focused: false,
            is_selected: false,
            accepts_crossing,
            no_cross_label: "",
            origin_mm: origin,
            size_mm: size,
        }
    }

    #[test]
    fn physical_mm_reachability_matches_engine_seam_epsilon() {
        let local = mk_box("local", (0.0, 0.0), (310.0, 195.0), true);
        let touching = mk_box("win", (311.5, 0.0), (600.0, 340.0), true);
        let detached = mk_box("gap", (315.0, 0.0), (200.0, 150.0), true);
        // Unclamped narrow phone (68mm wide) and near-corner crossing within SEAM_EPSILON_MM (1.5mm).
        let corner_phone = mk_box("phone", (911.5, 341.5), (68.0, 145.0), true);
        let pocket = mk_box("iphone", (-68.0, 0.0), (68.0, 145.0), false);

        let boxes = vec![local, touching, detached, corner_phone, pocket];
        let reach = compute_reachable_screens(&boxes);
        assert_eq!(reach, vec![true, true, false, true, false]);
    }
}
