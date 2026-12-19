//! Interactive multi-device spatial layout canvas rendered natively with `cpui::Ui::canvas`.
//!
//! Displays the local screen and all connected remote screens scaled proportionally by physical
//! millimeters, highlights active shared crossing seams in glowing Unbezel cobalt, supports
//! click-to-select, double-click-to-focus, and smooth drag-to-reposition with edge snapping.

use cpui::{Color, ColorStop, CursorIcon, Font, GradientShape, Rect, Sizing, Ui};

use crate::state::{AppSnapshot, platform_enum_label};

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
    subtitle: String,
    is_local: bool,
    is_focused: bool,
    is_selected: bool,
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
    let local_w_mm = local_spec.map_or(310.0, |d| d.physical_width_mm.max(120.0));
    let local_h_mm = local_spec.map_or(195.0, |d| d.physical_height_mm.max(80.0));
    let local_res = local_spec.map_or_else(
        || "--".to_owned(),
        |d| format!("{}×{}", d.pixel_width, d.pixel_height),
    );

    let mut boxes = Vec::with_capacity(1 + snap.connected_peers.len());
    boxes.push(ScreenBox {
        id: snap.local_id().to_owned(),
        title: format!("{}（本机）", snap.local_id()),
        subtitle: format!(
            "{} · {local_res}",
            platform_enum_label(snap.local_device.as_ref().map(|d| d.platform))
        ),
        is_local: true,
        is_focused: snap.active_focus == snap.local_id() || snap.connected_peers.is_empty(),
        is_selected: false,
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
        let w_mm = peer.device.display.physical_width_mm.max(72.0);
        let h_mm = peer.device.display.physical_height_mm.max(54.0);
        boxes.push(ScreenBox {
            title: id.clone(),
            subtitle: format!(
                "{} · {}×{} · {:.1}ms",
                platform_enum_label(Some(peer.device.platform)),
                peer.device.display.pixel_width,
                peer.device.display.pixel_height,
                peer.rtt_ms,
            ),
            is_local: false,
            is_focused: snap.active_focus == id,
            is_selected: selected_peer_id == Some(id.as_str()),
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

    let stage_h = 264.0_f32;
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

            // Deep spatial desk backdrop gradient
            let bg_stops = [
                ColorStop::new(Color::hex(0x1C2235), 0.0),
                ColorStop::new(Color::hex(0x10141F), 1.0),
            ];
            p.fill_gradient(
                Rect::new(0.0, 0.0, w, h),
                12.0,
                GradientShape::Linear(180.0),
                &bg_stops,
            );

            // Subtle alignment dot grid
            let dot_color = Color::hex(0xFFFFFF).alpha(0.08);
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

            let pad = 34.0;
            let (scale, origin_px) = if is_dragging && fixed_scale > 0.01 {
                (fixed_scale, fixed_origin)
            } else {
                let sx = ((w - pad * 2.0) / world_w).max(0.05);
                let sy = ((h - pad * 2.0) / world_h).max(0.05);
                let s = sx.min(sy).min(0.68);
                let cx = (w - (max_x - min_x) * s) * 0.5 - min_x * s;
                let cy = (h - (max_y - min_y) * s) * 0.5 - min_y * s;
                (s, (cx, cy))
            };
            computed_scale = scale;
            computed_origin = origin_px;

            // Draw each screen box
            let local_rect = boxes[0].rect_px(scale, origin_px);
            for b in &boxes {
                let r = b.rect_px(scale, origin_px);
                let fill = if b.is_local {
                    Color::hex(0x1E2942)
                } else if b.is_selected {
                    Color::hex(0x233460)
                } else {
                    Color::hex(0x1A2133)
                };
                let border_color = if b.is_focused {
                    Color::hex(0x4F73FF)
                } else if b.is_selected {
                    Color::hex(0x93C5FD)
                } else {
                    Color::hex(0x475569).alpha(0.65)
                };

                // Outer frame / border
                p.rounded(
                    Rect::new(r.x - 1.5, r.y - 1.5, r.w + 3.0, r.h + 3.0),
                    10.0,
                    border_color,
                );
                p.rounded(r, 8.5, fill);

                // Focus badge dot
                if b.is_focused {
                    p.rounded(
                        Rect::new(r.x + 10.0, r.y + 10.0, 7.0, 7.0),
                        3.5,
                        Color::hex(0x32D583),
                    );
                }

                // Title & metadata
                let title_font = Font::ui(12.5).bold();
                let sub_font = Font::ui(10.5);
                let tx = r.x + if b.is_focused { 22.0 } else { 10.0 };
                p.text(title_font, (tx, r.y + 8.0), &b.title, Color::hex(0xF8FAFC));
                if r.h >= 54.0 {
                    p.text(
                        sub_font,
                        (r.x + 10.0, r.y + 27.0),
                        &b.subtitle,
                        Color::hex(0x94A3B8),
                    );
                }
                if b.is_focused && r.h >= 72.0 {
                    p.text(
                        Font::ui(10.0).bold(),
                        (r.x + 10.0, r.y + r.h - 20.0),
                        "● 当前焦点",
                        Color::hex(0x6CE9A6),
                    );
                }

                // Glowing blue crossing seam when touching the local screen
                if !b.is_local {
                    draw_touching_seam(p, local_rect, r);
                }
            }

            // Hint footer inside stage
            let hint = if snap.connected_peers.is_empty() {
                "连接另一台设备后，此处将按真实物理尺寸显示屏幕并支持自由拖拽对齐"
            } else if is_dragging {
                "松开鼠标即可实时生效（自动吸附临近边缘，无需断开重连）"
            } else {
                "拖动远端屏幕调整跨屏位置 · 双击任意屏幕切换键鼠焦点"
            };
            let hint_font = Font::ui(11.0);
            let hw = p.measure(hint_font, hint);
            p.text(
                hint_font,
                (((w - hw) * 0.5).max(12.0), h - 22.0),
                hint,
                Color::hex(0x94A3B8).alpha(0.9),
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
        let snapped = snap_to_local_edges(raw_x, raw_y, peer_size, (local_w_mm, local_h_mm));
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

fn snap_to_local_edges(
    mut x: f32,
    mut y: f32,
    peer_size: (f32, f32),
    local_size: (f32, f32),
) -> (f32, f32) {
    let snap_thresh = 24.0;
    let (pw, ph) = peer_size;
    let (lw, lh) = local_size;

    // Snap horizontal edges against local screen
    if (x - lw).abs() < snap_thresh {
        x = lw;
    } else if (x + pw).abs() < snap_thresh {
        x = -pw;
    } else if x.abs() < snap_thresh {
        x = 0.0;
    }

    // Snap vertical edges against local screen
    if (y - lh).abs() < snap_thresh {
        y = lh;
    } else if (y + ph).abs() < snap_thresh {
        y = -ph;
    } else if y.abs() < snap_thresh {
        y = 0.0;
    } else if ((y + ph * 0.5) - lh * 0.5).abs() < snap_thresh {
        y = (lh - ph) * 0.5;
    }

    (x.round(), y.round())
}

fn draw_touching_seam(p: &mut cpui::Painter<'_>, a: Rect, b: Rect) {
    let tol = 6.0;
    let glow = Color::hex(0x4F73FF);
    let halo = Color::hex(0x60A5FA).alpha(0.35);

    // Peer on right of local
    if (b.x - (a.x + a.w)).abs() <= tol {
        let y0 = a.y.max(b.y) + 4.0;
        let y1 = (a.y + a.h).min(b.y + b.h) - 4.0;
        if y1 > y0 {
            let x = a.x + a.w;
            p.line((x, y0), (x, y1), 6.0, halo);
            p.line((x, y0), (x, y1), 2.5, glow);
        }
    }
    // Peer on left of local
    if ((b.x + b.w) - a.x).abs() <= tol {
        let y0 = a.y.max(b.y) + 4.0;
        let y1 = (a.y + a.h).min(b.y + b.h) - 4.0;
        if y1 > y0 {
            let x = a.x;
            p.line((x, y0), (x, y1), 6.0, halo);
            p.line((x, y0), (x, y1), 2.5, glow);
        }
    }
    // Peer below local
    if (b.y - (a.y + a.h)).abs() <= tol {
        let x0 = a.x.max(b.x) + 4.0;
        let x1 = (a.x + a.w).min(b.x + b.w) - 4.0;
        if x1 > x0 {
            let y = a.y + a.h;
            p.line((x0, y), (x1, y), 6.0, halo);
            p.line((x0, y), (x1, y), 2.5, glow);
        }
    }
    // Peer above local
    if ((b.y + b.h) - a.y).abs() <= tol {
        let x0 = a.x.max(b.x) + 4.0;
        let x1 = (a.x + a.w).min(b.x + b.w) - 4.0;
        if x1 > x0 {
            let y = a.y;
            p.line((x0, y), (x1, y), 6.0, halo);
            p.line((x0, y), (x1, y), 2.5, glow);
        }
    }
}
