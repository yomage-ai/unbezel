//! Physical 2D screen layout (AC Spatial Stage).
//!
//! Drawing, hit testing, ghost snap slots, alignment guides, and quick relative placement
//! share one physical-millimeter transform.
use cpui::{
    Color, ColorStop, CursorIcon, FillRule, Font, GradientShape, IconName, LineCap, Painter, Path,
    Rect, Sizing, StrokeStyle, Theme, Ui,
};
use unbezel_proto::{Edge, EdgePortalSlot, Platform};
use unbezel_runtime::{SEAM_EPSILON_MM, screens_can_cross};

use crate::{
    UiCommand, UnbezelApp, brand_ink, brand_wash,
    desk::focus_ink,
    device_icon,
    state::AppSnapshot,
    truncate_to_width,
};

type Point = (f32, f32);

const MIN_PORTAL_SPAN: f32 = 0.20;

#[derive(Debug)]
pub(super) struct StageDragState {
    active: Option<ScreenDrag>,
    portal_resize: Option<PortalResizeDrag>,
    transform: Transform,
    zoom_pct: u16,
    menu: Option<ScreenMenu>,
    was_pressed: bool,
    last_click: Option<String>,
}

impl Default for StageDragState {
    fn default() -> Self {
        Self {
            active: None,
            portal_resize: None,
            transform: Transform::default(),
            zoom_pct: 100,
            menu: None,
            was_pressed: false,
            last_click: None,
        }
    }
}

#[derive(Debug, Clone)]
struct PortalResizeDrag {
    device_id: String,
    generation: u64,
    edge: Edge,
    is_start: bool,
    slot: EdgePortalSlot,
    adjacent_peer: Option<(String, EdgePortalSlot)>,
}

#[derive(Debug, Clone)]
struct PortalResizeHandle {
    device_id: String,
    generation: u64,
    edge: Edge,
    is_start: bool,
    slot: EdgePortalSlot,
    center: Point,
}

#[derive(Debug)]
struct ScreenMenu {
    id: String,
    trigger: Rect,
    open: bool,
}

#[derive(Debug)]
struct ScreenDrag {
    id: String,
    generation: u64,
    start_px: Point,
    start_mm: Point,
    live_mm: Point,
    guides: Vec<SnapGuide>,
    moved: bool,
}

#[derive(Debug, Clone, Copy)]
enum GuideAxis {
    X,
    Y,
}

#[derive(Debug, Clone, Copy)]
struct SnapGuide {
    axis: GuideAxis,
    coord_mm: f32,
    label: &'static str,
    anchor_origin: Point,
    anchor_size: Point,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelativeSide {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeAlign {
    Start,
    Center,
    End,
}

#[derive(Debug, Clone)]
struct SeamMidpoint {
    center: Point,
    vertical: bool,
    is_slide: bool,
    target_id: String,
    target_is_local: bool,
    target_gen: u64,
    key_a: String,
    key_b: String,
    gen_a: u64,
    gen_b: u64,
    layout_sig: (i32, i32, i32, i32),
}

impl StageDragState {
    pub(super) fn retain_connected(&mut self, snap: &AppSnapshot) {
        let gone = |id: &str| !snap.screen_peers().any(|p| p.device.id.as_str() == id);
        if self
            .active
            .as_ref()
            .is_some_and(|d| snap.screen_generation(&d.id) != Some(d.generation))
        {
            self.active = None;
        }
        if self
            .portal_resize
            .as_ref()
            .is_some_and(|d| snap.screen_generation(&d.device_id) != Some(d.generation))
        {
            self.portal_resize = None;
        }
        if self.menu.as_ref().is_some_and(|menu| gone(&menu.id)) {
            self.menu = None;
        }
        if self
            .last_click
            .as_deref()
            .is_some_and(|id| id != snap.local_id() && gone(id))
        {
            self.last_click = None;
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Transform {
    scale: f32,
    origin: Point,
}

impl Transform {
    fn fit(boxes: &[ScreenBox], (w, h): Point, zoom_pct: u16) -> Self {
        let (lw, lh) = boxes[0].size_mm;
        let (mut x0, mut y0, mut x1, mut y1) = (0.0_f32, 0.0_f32, lw, lh);
        for b in boxes {
            x0 = x0.min(b.origin_mm.0);
            y0 = y0.min(b.origin_mm.1);
            x1 = x1.max(b.origin_mm.0 + b.size_mm.0);
            y1 = y1.max(b.origin_mm.1 + b.size_mm.1);
        }
        // Reserve top breathing room for zoom controls and bottom room for the contextual dock.
        let sx = (w - 104.) / (x1 - x0).max(lw * 2.);
        let sy = (h - 116.) / (y1 - y0).max(lh * 1.4);
        let base_scale = sx.min(sy).clamp(0.001, 0.88);
        let scale = (base_scale * (f32::from(zoom_pct) / 100.0)).clamp(0.001, 1.35);
        Self {
            scale,
            origin: (
                w * 0.5 - x0.midpoint(x1) * scale,
                (h - 12.) * 0.5 - y0.midpoint(y1) * scale,
            ),
        }
    }

    fn point(self, mm: Point) -> Point {
        (
            self.origin.0 + mm.0 * self.scale,
            self.origin.1 + mm.1 * self.scale,
        )
    }

    fn rect(self, b: &ScreenBox) -> Rect {
        Rect::new(
            self.origin.0 + b.origin_mm.0 * self.scale,
            self.origin.1 + b.origin_mm.1 * self.scale,
            (b.size_mm.0 * self.scale).max(26.),
            (b.size_mm.1 * self.scale).max(26.),
        )
    }

    fn mm_rect(self, origin: Point, size: Point) -> Rect {
        Rect::new(
            self.origin.0 + origin.0 * self.scale,
            self.origin.1 + origin.1 * self.scale,
            (size.0 * self.scale).max(26.),
            (size.1 * self.scale).max(26.),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceForm {
    Laptop,
    Monitor,
    Phone,
}

fn form_for_platform(platform: Platform, size_mm: Point) -> DeviceForm {
    match platform {
        Platform::Android | Platform::Ios => DeviceForm::Phone,
        Platform::MacOs if size_mm.0 <= 380. => DeviceForm::Laptop,
        _ => DeviceForm::Monitor,
    }
}

#[derive(Clone)]
struct ScreenBox {
    // Placement and selection are device-wide. Painting and hit testing use
    // the actual panels inside this footprint, never the unlit corners.
    panels: Vec<(Point, Point)>,
    panel_number: usize,
    id: String,
    generation: u64,
    icon: IconName,
    form: DeviceForm,
    is_local: bool,
    is_focused: bool,
    is_selected: bool,
    is_receiving: bool,
    is_slide_screen: bool,
    is_viewing: bool,
    is_dormant: bool,
    portal_slot: Option<EdgePortalSlot>,
    seam_edge: Option<Edge>,
    is_bridged: bool,
    path_tooltip: String,
    accepts_crossing: bool,
    /// In place, but dark. Explicit entry triggers remote display wake.
    screen_off: bool,
    origin_mm: Point,
    size_mm: Point,
    lift: f32,
}

/// Snaps a proportional edge ratio (`0.0..=1.0`) to 1/3, 1/2, and 2/3 ticks within ±3%.
pub(crate) fn snap_portal_ratio(raw: f32) -> f32 {
    let clamped = raw.clamp(0.0, 1.0);
    for tick in [0.0_f32, 1.0 / 3.0, 0.5, 2.0 / 3.0, 1.0] {
        if (clamped - tick).abs() <= 0.03 {
            return tick;
        }
    }
    (clamped * 100.0).round() / 100.0
}

/// Applies a live drag on either boundary of `slot`, preserving a minimum 20% span and snapping
/// cleanly to `1/2` and `1/3` edge ticks.
pub(crate) fn apply_portal_handle_drag(
    slot: EdgePortalSlot,
    is_start: bool,
    raw_ratio: f32,
) -> EdgePortalSlot {
    let snapped = snap_portal_ratio(raw_ratio);
    if is_start {
        let start = snapped.clamp(0.0, (slot.end_ratio - MIN_PORTAL_SPAN).max(0.0));
        EdgePortalSlot::new(slot.edge, start, slot.end_ratio).unwrap_or(slot)
    } else {
        let end = snapped.clamp((slot.start_ratio + MIN_PORTAL_SPAN).min(1.0), 1.0);
        EdgePortalSlot::new(slot.edge, slot.start_ratio, end).unwrap_or(slot)
    }
}

/// Computes non-overlapping visual `(origin_mm, size_mm)` along `local`'s `slot.edge` strictly
/// scoped to `[slot.start_ratio .. slot.end_ratio]` so multiple `SlideScreen` peers sharing an
/// edge render cleanly side-by-side without physical millimeter overlap collisions.
pub(crate) fn portal_slot_visual_rect_mm(
    local_size: Point,
    peer_size: Point,
    slot: EdgePortalSlot,
) -> (Point, Point) {
    let (lw, lh) = (local_size.0.max(30.0), local_size.1.max(30.0));
    let (pw, ph) = (peer_size.0.max(30.0), peer_size.1.max(30.0));
    let aspect = (pw / ph).clamp(0.35, 2.8);
    let span = slot.span().clamp(MIN_PORTAL_SPAN, 1.0);
    let mid = slot.midpoint().clamp(0.0, 1.0);
    let gap = if span < 0.99 { 6.0 } else { 0.0 };

    match slot.edge {
        Edge::Right => {
            let max_h = (lh * span - gap).max(32.0);
            let h = ph.min(max_h);
            let w = (h * aspect).clamp(36.0, pw.min(lw * 1.15));
            (
                (lw, (lh * mid - h * 0.5).clamp(lh * slot.start_ratio, (lh * slot.end_ratio - h).max(0.0))),
                (w, h),
            )
        }
        Edge::Left => {
            let max_h = (lh * span - gap).max(32.0);
            let h = ph.min(max_h);
            let w = (h * aspect).clamp(36.0, pw.min(lw * 1.15));
            (
                (-w, (lh * mid - h * 0.5).clamp(lh * slot.start_ratio, (lh * slot.end_ratio - h).max(0.0))),
                (w, h),
            )
        }
        Edge::Top => {
            let max_w = (lw * span - gap).max(32.0);
            let w = pw.min(max_w);
            let h = (w / aspect).clamp(32.0, ph.min(lh * 1.15));
            (
                ((lw * mid - w * 0.5).clamp(lw * slot.start_ratio, (lw * slot.end_ratio - w).max(0.0)), -h),
                (w, h),
            )
        }
        Edge::Bottom => {
            let max_w = (lw * span - gap).max(32.0);
            let w = pw.min(max_w);
            let h = (w / aspect).clamp(32.0, ph.min(lh * 1.15));
            (
                ((lw * mid - w * 0.5).clamp(lw * slot.start_ratio, (lw * slot.end_ratio - w).max(0.0)), lh),
                (w, h),
            )
        }
    }
}

fn monitor_geometry(display: unbezel_proto::DisplaySpec, monitors: &[unbezel_proto::MonitorRect]) -> Vec<(Point, Point)> {
    let (sx, sy) = (display.px_per_mm_x(), display.px_per_mm_y());
    monitors.iter().map(|m| (
        (m.x as f32 / sx, m.y as f32 / sy),
        (m.width as f32 / sx, m.height as f32 / sy)
    )).collect()
}

impl ScreenBox {
    fn panels_at(&self, origin: Point) -> impl Iterator<Item = (Point, Point)> + '_ {
        (0..self.panels.len().max(1)).map(move |i| {
            let ((x, y), size) = self.panels.get(i).copied().unwrap_or(((0., 0.), self.size_mm));
            ((origin.0 + x, origin.1 + y), size)
        })
    }

    fn touches_at(&self, origin: Point, other: &Self, other_origin: Point) -> bool {
        screens_can_cross(origin, self.size_mm, other_origin, other.size_mm)
            && self.panels_at(origin).any(|(a, size_a)| {
                other.panels_at(other_origin).any(|(b, size_b)| screens_can_cross(a, size_a, b, size_b))
            })
    }

    fn split_panels(&self) -> impl Iterator<Item = Self> + '_ {
        self.panels_at(self.origin_mm).enumerate().map(|(index, (origin_mm, size_mm))| {
            let mut panel = self.clone();
            if !self.panels.is_empty() {
                panel.panels.clear();
                panel.panel_number = index + 1;
                panel.origin_mm = origin_mm;
                panel.size_mm = size_mm;
                if index > 0 { panel.form = DeviceForm::Monitor; }
            }
            panel
        })
    }
}

fn rect_intersection(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.w).min(b.x + b.w);
    let y1 = (a.y + a.h).min(b.y + b.h);
    (x1 > x0 && y1 > y0).then_some(Rect::new(x0, y0, x1 - x0, y1 - y0))
}

#[allow(clippy::too_many_lines)]
fn screens(ui: &mut Ui<'_>, app: &UnbezelApp) -> Vec<ScreenBox> {
    let snap = &app.snap;
    let selected = if ui.files_hovering() {
        None
    } else {
        app.selected_peer_id.as_deref()
    };
    let dragging = app.stage_drag.active.as_ref().filter(|d| d.moved);
    let active_remote = app.active_remote_screen_id();
    let mut boxes = Vec::with_capacity(1 + snap.connected_peers.len());
    let local = snap.local_device.as_ref();
    let local_platform = local.map_or(Platform::MacOs, |d| d.platform);
    let local_size = local
        .filter(|d| d.display.is_valid())
        .map_or((310., 195.), |d| {
            (d.display.physical_width_mm, d.display.physical_height_mm)
        });
    boxes.push(ScreenBox {
        panels: local.map_or_default(|d| monitor_geometry(d.display, &snap.local_monitors)),
        panel_number: 0,
        id: snap.local_id().to_owned(),
        generation: 0,
        icon: device_icon(local_platform),
        form: form_for_platform(local_platform, local_size),
        is_local: true,
        is_focused: snap.active_focus == snap.local_id(),
        is_selected: selected == Some(snap.local_id()),
        is_receiving: false,
        is_slide_screen: false,
        is_viewing: false,
        is_dormant: false,
        portal_slot: None,
        seam_edge: None,
        is_bridged: false,
        path_tooltip: "本机".to_owned(),
        accepts_crossing: true,
        screen_off: false,
        origin_mm: (0., 0.),
        size_mm: local_size,
        lift: 0.,
    });
    for peer in snap.screen_peers() {
        let id = peer.device.id.as_str();
        let pos = dragging.filter(|d| d.id == id);
        let display = peer.device.display;
        let base_size_mm = if display.is_valid() {
            (display.physical_width_mm, display.physical_height_mm)
        } else {
            (72., 54.)
        };
        let is_slide = snap.is_slide_screen(id);
        let active_portal = app
            .stage_drag
            .portal_resize
            .as_ref()
            .and_then(|r| {
                if r.device_id == id {
                    Some(r.slot)
                } else {
                    r.adjacent_peer
                        .as_ref()
                        .filter(|(aid, _)| aid == id)
                        .map(|(_, s)| *s)
                }
            })
            .or(peer.portal_slot);
        let (resolved_origin, resolved_size, panels) =
            if pos.is_none() && is_slide && let Some(slot) = active_portal {
                let (o, s) = portal_slot_visual_rect_mm(local_size, base_size_mm, slot);
                (o, s, Vec::new())
            } else {
                (
                    pos.map_or((peer.origin_x_mm, peer.origin_y_mm), |d| d.live_mm),
                    base_size_mm,
                    monitor_geometry(display, &peer.monitors),
                )
            };
        let receiving = app.delivery.highlights(id);
        boxes.push(ScreenBox {
            panels,
            panel_number: 0,
            id: id.to_owned(),
            generation: peer.generation,
            icon: device_icon(peer.device.platform),
            form: form_for_platform(peer.device.platform, base_size_mm),
            is_local: false,
            is_focused: snap.active_focus == id,
            is_selected: selected == Some(id) || receiving,
            is_receiving: receiving,
            is_slide_screen: is_slide,
            is_viewing: active_remote == Some(id),
            is_dormant: !peer.connected && peer.reachable,
            portal_slot: active_portal,
            seam_edge: peer.seam_edge,
            is_bridged: peer.is_bridged,
            path_tooltip: AppSnapshot::peer_path_tooltip(peer),
            accepts_crossing: (!peer.layout_conflict || active_portal.is_some()) || pos.is_some(),
            screen_off: peer.screen_off,
            origin_mm: resolved_origin,
            size_mm: resolved_size,
            lift: ui.animate(("screen lift", id), if pos.is_some() { 1. } else { 0. }),
        });
    }
    boxes
}

impl UnbezelApp {
    pub(super) fn render_spatial_stage(&mut self, ui: &mut Ui<'_>) {
        let boxes = screens(ui, self);
        let reachable = compute_reachable_screens(&boxes);
        let height = (ui.window_size().1 * 0.44).clamp(264., 440.);
        let mut view = self.stage_drag.transform;
        let zoom_pct = self.stage_drag.zoom_pct;
        let active = self.stage_drag.active.as_ref();
        let fixed = active.is_some();
        let moving = active
            .filter(|d| d.moved)
            .and_then(|d| boxes.iter().position(|b| b.id == d.id));
        let guides: Vec<SnapGuide> = active
            .filter(|d| d.moved)
            .map_or_default(|d| d.guides.clone());
        let blocked = moving.is_some_and(|i| {
            matches!(
                plan_stage_drag_drop(
                    &self.snap,
                    &boxes,
                    &boxes[i].id,
                    boxes[i].generation,
                    boxes[i].origin_mm,
                ),
                StageDragOutcome::Blocked
            )
        });
        let ghost_slots = moving
            .map_or_default(|i| compute_ghost_slots(&self.snap, &boxes, &reachable, i));

        let (panels, panel_reach): (Vec<_>, Vec<_>) = boxes.iter().zip(&reachable)
            .flat_map(|(group, &ok)| group.split_panels().map(move |panel| (panel, ok)))
            .unzip();
        let mut seam_midpoints = Vec::new();
        let mut portal_handles = Vec::new();

        ui.column().w_fill().h(height).children(|ui| {
            let response = ui
                .canvas(Sizing::FILL, height)
                .rounded(18)
                .track_pointer()
                .aria_label("屏幕排列，拖动调整位置，双击切换键鼠")
                .paint(|p| {
                    let size = p.size();
                    if size.0 <= 1. || size.1 <= 1. {
                        return;
                    }
                    if (!fixed && self.stage_drag.portal_resize.is_none()) || view.scale <= 0. {
                        view = Transform::fit(&boxes, size, zoom_pct);
                    }
                    let (mids, handles) = paint_stage(
                        p,
                        &panels,
                        &panel_reach,
                        view,
                        moving.map(|i| &boxes[i]),
                        blocked,
                        &ghost_slots,
                        &guides,
                    );
                    seam_midpoints = mids;
                    portal_handles = handles;
                });
            self.stage_drag.transform = view;
            let rect = response.rect();
            for screen in panels.iter().filter(|b| !b.is_local) {
                if let Some(recipient) = self.snap.file_recipient(&screen.id) {
                    let r = view.rect(screen);
                    let abs = Rect::new(r.x + rect.x, r.y + rect.y, r.w, r.h);
                    if let Some(visible) = rect_intersection(abs, rect) {
                        self.delivery.register(visible, recipient);
                    }
                }
            }

            self.stage_zoom_controls(ui);
            self.stage_seam_controls(ui, &seam_midpoints);
            self.stage_footer(ui, &boxes, &reachable, moving, blocked);

            let pointer = ui.pointer().map(|(x, y)| (x - rect.x, y - rect.y));
            let inside_canvas =
                pointer.filter(|&(x, y)| x >= 0. && y >= 0. && x <= rect.w && y <= rect.h);
            let hit = inside_canvas
                .and_then(|(x, y)| panels.iter().rev().find(|b| view.rect(b).contains(x, y)));
            if !ui.files_hovering() {
                let hovered = hit.filter(|_| response.hovered());
                if !self.stage_portal_resize_input(ui, &boxes, &portal_handles, &response, pointer) {
                    self.stage_input(ui, &boxes, response, pointer, hit);
                }
                self.stage_menu(ui, &boxes, hovered, pointer, view, rect);
            }
        });
    }

    fn stage_zoom_controls(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let ((), resp) = ui
            .row()
            .absolute()
            .top(10)
            .right(12)
            .px(4)
            .py(3)
            .gap(2)
            .rounded(10)
            .bg(theme.surface.alpha(0.92))
            .border(1, theme.border)
            .items_center()
            .children_with_response(|ui| {
                if ui
                    .button("缩小画布")
                    .icon(IconName::Minus)
                    .icon_only()
                    .ghost()
                    .small()
                    .disabled(self.stage_drag.zoom_pct <= 70)
                    .tooltip("缩小画布")
                    .clicked()
                {
                    self.stage_drag.zoom_pct = self.stage_drag.zoom_pct.saturating_sub(15).max(70);
                }
                if ui
                    .button(format!("{}%", self.stage_drag.zoom_pct))
                    .ghost()
                    .small()
                    .tooltip("点击还原自适应缩放")
                    .clicked()
                {
                    self.stage_drag.zoom_pct = 100;
                }
                if ui
                    .button("放大画布")
                    .icon(IconName::Plus)
                    .icon_only()
                    .ghost()
                    .small()
                    .disabled(self.stage_drag.zoom_pct >= 145)
                    .tooltip("放大画布")
                    .clicked()
                {
                    self.stage_drag.zoom_pct = (self.stage_drag.zoom_pct + 15).min(145);
                }
            });
        self.delivery.block(resp.rect());
    }

    fn stage_seam_controls(&mut self, ui: &mut Ui<'_>, midpoints: &[SeamMidpoint]) {
        if midpoints.is_empty() {
            return;
        }
        let theme = ui.theme();
        let pill_theme = seam_pill_theme(&theme, false);
        let slide_pill_theme = seam_pill_theme(&theme, true);
        let mut focus_target: Option<String> = None;
        for m in midpoints {
            let label = if m.is_slide {
                if m.target_is_local {
                    format!("返回 {}", m.target_id)
                } else {
                    format!("滑入 {} 画面", m.target_id)
                }
            } else {
                format!("切换键鼠到 {}", m.target_id)
            };
            let icon = if m.vertical {
                IconName::ArrowLeftRight
            } else {
                IconName::ChevronUpDown
            };
            let btn_theme = if m.is_slide {
                slide_pill_theme
            } else {
                pill_theme
            };
            let (clicked, resp) = ui.key(
                (
                    "seam_switch",
                    m.key_a.as_str(),
                    m.key_b.as_str(),
                    m.gen_a,
                    m.gen_b,
                    m.target_id.as_str(),
                    m.is_slide,
                    m.layout_sig,
                ),
                |ui| {
                    ui.row()
                        .absolute()
                        .left(m.center.0 - 14.0)
                        .top(m.center.1 - 14.0)
                        .children_with_response(|ui| {
                            let mut hit = false;
                            ui.with_theme(btn_theme, |ui| {
                                hit = ui
                                    .button(&label)
                                    .icon(icon)
                                    .icon_only()
                                    .outline()
                                    .small()
                                    .tooltip(&label)
                                    .clicked();
                            });
                            hit
                        })
                },
            );
            self.delivery.block(resp.rect());
            if clicked
                && (m.target_is_local
                    || self.snap.screen_generation(&m.target_id) == Some(m.target_gen))
            {
                focus_target = Some(m.target_id.clone());
            }
        }
        if let Some(device_id) = focus_target {
            self.send(UiCommand::FocusDevice { device_id });
            ui.request_repaint();
        }
    }

    fn stage_menu(
        &mut self,
        ui: &mut Ui<'_>,
        boxes: &[ScreenBox],
        hit: Option<&ScreenBox>,
        pointer: Option<Point>,
        view: Transform,
        canvas_rect: Rect,
    ) {
        let prior = self.stage_drag.menu.take();
        if self.stage_drag.active.is_some() {
            return;
        }
        // The trigger takes hover away from the canvas and can extend outside a small screen.
        let screen = prior
            .as_ref()
            .filter(|menu| menu.open || pointer.is_some_and(|(x, y)| menu.trigger.contains(x, y)))
            .and_then(|menu| boxes.iter().find(|b| b.id == menu.id))
            .or(hit);
        let Some(b) = screen.filter(|b| !b.is_local) else {
            return;
        };
        let r = view.rect(b);
        let visible = rect_intersection(r, Rect::new(0., 0., canvas_rect.w, canvas_rect.h));
        let Some(vis) = visible else {
            return;
        };
        let id = b.id.as_str();
        let (x, y) = if vis.w >= 100. && vis.h >= 80. {
            (vis.x + vis.w - 36., vis.y + 8.)
        } else {
            (
                (vis.x + vis.w - 5.).clamp(8.0, (canvas_rect.w - 38.0).max(8.0)),
                (vis.y - 26.).clamp(8.0, (canvas_rect.h - 38.0).max(8.0)),
            )
        };
        let border = ui.theme().border;
        let (open, resp) = ui.key(("screen menu", id), |ui| {
            ui.row()
                .absolute()
                .left(x)
                .top(y)
                .rounded(8)
                .bg_surface()
                .border(1, border)
                .children_with_response(|ui| self.render_device_menu(ui, id))
        });
        self.delivery.block(resp.rect());
        self.stage_drag.menu = Some(ScreenMenu {
            id: id.to_owned(),
            trigger: Rect::new(x - 2., y - 2., 34., 34.),
            open,
        });
    }

    #[allow(clippy::too_many_lines)]
    fn stage_portal_resize_input(
        &mut self,
        ui: &mut Ui<'_>,
        boxes: &[ScreenBox],
        handles: &[PortalResizeHandle],
        response: &cpui::Response,
        pointer: Option<Point>,
    ) -> bool {
        let local_rect = self.stage_drag.transform.rect(&boxes[0]);
        if let Some(mut drag) = self.stage_drag.portal_resize.clone() {
            if let Some((px, py)) = pointer {
                let raw_ratio = match drag.edge {
                    Edge::Left | Edge::Right => {
                        ((py - local_rect.y) / local_rect.h.max(1.0)).clamp(0.0, 1.0)
                    }
                    Edge::Top | Edge::Bottom => {
                        ((px - local_rect.x) / local_rect.w.max(1.0)).clamp(0.0, 1.0)
                    }
                };
                let next_slot = apply_portal_handle_drag(drag.slot, drag.is_start, raw_ratio);
                let boundary = if drag.is_start {
                    next_slot.start_ratio
                } else {
                    next_slot.end_ratio
                };
                if let Some((adj_id, adj_orig)) = drag.adjacent_peer.clone() {
                    let adj_next = apply_portal_handle_drag(adj_orig, !drag.is_start, boundary);
                    if adj_next.span() >= MIN_PORTAL_SPAN - 0.001 && !next_slot.overlaps(&adj_next)
                    {
                        drag.slot = next_slot;
                        drag.adjacent_peer = Some((adj_id, adj_next));
                    }
                } else {
                    drag.slot = next_slot;
                }
                self.stage_drag.portal_resize = Some(drag.clone());
                ui.set_cursor(if drag.edge.is_horizontal_crossing() {
                    CursorIcon::ResizeVertical
                } else {
                    CursorIcon::ResizeHorizontal
                });
                ui.request_repaint();
            }
            if !response.pressed() {
                self.stage_drag.portal_resize = None;
                self.stage_drag.was_pressed = false;
                if self.snap.screen_generation(&drag.device_id) == Some(drag.generation) {
                    self.send(UiCommand::SetPeerPortalSlot {
                        device_id: drag.device_id,
                        slot: Some(drag.slot),
                    });
                    if let Some((adj_id, adj_slot)) = drag.adjacent_peer {
                        self.send(UiCommand::SetPeerPortalSlot {
                            device_id: adj_id,
                            slot: Some(adj_slot),
                        });
                    }
                }
                ui.request_repaint();
            }
            return true;
        }

        let Some((px, py)) = pointer else {
            return false;
        };
        let hit_handle = handles
            .iter()
            .find(|h| (h.center.0 - px).hypot(h.center.1 - py) <= 9.0);
        if let Some(h) = hit_handle {
            ui.set_cursor(if h.edge.is_horizontal_crossing() {
                CursorIcon::ResizeVertical
            } else {
                CursorIcon::ResizeHorizontal
            });
            ui.tooltip(response, "拖动调整门户边段比例（最小 20%，自动吸附 1/2 与 1/3）");
            let started = response.pressed() && !self.stage_drag.was_pressed;
            if started {
                self.stage_drag.was_pressed = true;
                let boundary = if h.is_start {
                    h.slot.start_ratio
                } else {
                    h.slot.end_ratio
                };
                let adjacent_peer = boxes.iter().find_map(|b| {
                    if b.is_local || b.id == h.device_id {
                        return None;
                    }
                    let other_slot = b.portal_slot?;
                    if other_slot.edge != h.edge {
                        return None;
                    }
                    let touches = if h.is_start {
                        (other_slot.end_ratio - boundary).abs() <= 0.03
                    } else {
                        (other_slot.start_ratio - boundary).abs() <= 0.03
                    };
                    touches.then(|| (b.id.clone(), other_slot))
                });
                self.stage_drag.portal_resize = Some(PortalResizeDrag {
                    device_id: h.device_id.clone(),
                    generation: h.generation,
                    edge: h.edge,
                    is_start: h.is_start,
                    slot: h.slot,
                    adjacent_peer,
                });
                ui.request_repaint();
                return true;
            }
        }
        false
    }

    fn stage_cursor(
        ui: &mut Ui<'_>,
        response: &cpui::Response,
        dragging: bool,
        hit: Option<&ScreenBox>,
    ) {
        if dragging {
            ui.set_cursor(CursorIcon::Grabbing);
        } else if response.hovered()
            && let Some(screen) = hit
        {
            ui.set_cursor(if screen.is_local {
                CursorIcon::Pointer
            } else {
                CursorIcon::Grab
            });
            let is_phone = screen.form == DeviceForm::Phone;
            let mode_suffix = if screen.is_local {
                ""
            } else if screen.is_viewing {
                " · 画面中"
            } else if screen.is_slide_screen {
                if is_phone {
                    " · 滑出小窗"
                } else {
                    " · 滑入本屏"
                }
            } else {
                " · 实体邻屏"
            };
            let path_suffix = if screen.is_local || screen.path_tooltip.is_empty() {
                String::new()
            } else {
                format!(" · {}", screen.path_tooltip)
            };
            let bridge_suffix = if screen.is_bridged {
                " · 链路桥接"
            } else {
                ""
            };
            ui.tooltip(
                response,
                format!(
                    "{}（{} × {} mm）· {}{}{}{} · {}",
                    screen.id,
                    screen.size_mm.0.round() as i32,
                    screen.size_mm.1.round() as i32,
                    if screen.is_local {
                        "本机"
                    } else if screen.panel_number > 0 {
                        "拖动整台设备"
                    } else {
                        "拖动排列"
                    },
                    mode_suffix,
                    path_suffix,
                    bridge_suffix,
                    if screen.screen_off {
                        "已息屏 · 双击唤醒并进入"
                    } else if screen.is_dormant {
                        "双击按需接通并滑入"
                    } else if screen.is_slide_screen {
                        if is_phone {
                            "双击滑出手机小窗"
                        } else {
                            "双击滑入画面"
                        }
                    } else {
                        "双击切换键鼠"
                    }
                ),
            );
        }
    }

    #[allow(clippy::too_many_lines)]
    fn stage_input(
        &mut self,
        ui: &mut Ui<'_>,
        boxes: &[ScreenBox],
        response: cpui::Response,
        pointer: Option<Point>,
        hit: Option<&ScreenBox>,
    ) {
        let drag = &mut self.stage_drag;
        let started = response.pressed() && !drag.was_pressed;
        drag.was_pressed = response.pressed();
        Self::stage_cursor(ui, &response, drag.active.is_some(), hit);

        if started
            && drag.active.is_none()
            && let (Some(b), Some(start_px)) = (hit, pointer)
        {
            self.selected_peer_id = Some(b.id.clone());
            if !b.is_local
                && let Some(group) = boxes.iter().find(|group| group.id == b.id)
                && let Some(generation) = self.snap.screen_generation(&b.id)
            {
                drag.active = Some(ScreenDrag {
                    generation,
                    id: b.id.clone(),
                    start_px,
                    start_mm: group.origin_mm,
                    live_mm: group.origin_mm,
                    guides: Vec::new(),
                    moved: false,
                });
            }
            ui.request_repaint();
        }
        if let Some(d) = &mut drag.active
            && let Some((px, py)) = pointer
        {
            let (dx, dy) = (px - d.start_px.0, py - d.start_px.1);
            if (d.moved || dx.hypot(dy) >= 3.)
                && drag.transform.scale > 0.
                && let Some(b) = boxes.iter().find(|b| b.id == d.id)
            {
                let anchors: Vec<_> = boxes
                    .iter()
                    .filter(|b| b.id != d.id && b.accepts_crossing)
                    .flat_map(|b| b.panels_at(b.origin_mm))
                    .collect();
                let (live_mm, guides) = snap_to_other_edges(
                    d.start_mm.0 + dx / drag.transform.scale,
                    d.start_mm.1 + dy / drag.transform.scale,
                    b.size_mm,
                    &anchors,
                );
                if !d.moved || live_mm != d.live_mm || guides.len() != d.guides.len() {
                    d.live_mm = live_mm;
                    d.guides = guides;
                    d.moved = true;
                    ui.request_repaint();
                }
            }
        }
        if !response.pressed()
            && let Some(d) = drag.active.take()
            && d.moved
        {
            drag.last_click = None;
            if response.released()
                && pointer.is_some()
                && self.snap.screen_generation(&d.id) == Some(d.generation)
                && let StageDragOutcome::Commit(cmds) =
                    plan_stage_drag_drop(&self.snap, boxes, &d.id, d.generation, d.live_mm)
            {
                for cmd in cmds {
                    self.send(cmd);
                }
            }
            ui.request_repaint();
            return;
        }
        if response.clicked() {
            self.selected_peer_id = hit.map(|b| b.id.clone());
            let same_screen = drag.last_click == self.selected_peer_id;
            drag.last_click.clone_from(&self.selected_peer_id);
            if response.double_clicked()
                && same_screen
                && let Some(b) = hit
            {
                self.focus_screen(ui, &b.id);
            }
            ui.request_repaint();
        }
    }

    fn render_detached_recovery_pill(
        &mut self,
        ui: &mut Ui<'_>,
        boxes: &[ScreenBox],
        reachable: &[bool],
        det_idx: usize,
        b: &ScreenBox,
    ) {
        let theme = ui.theme();
        let warn = if theme.is_dark() {
            Color::hex(0xFFC96F)
        } else {
            Color::hex(0x995700)
        };
        let warn_bg = if theme.is_dark() {
            Color::hex(0x2E2212)
        } else {
            Color::hex(0xFFF7EA)
        };
        let warn_border = if theme.is_dark() {
            Color::hex(0x6E4E1F)
        } else {
            Color::hex(0xF2C785)
        };
        let reason = if b.accepts_crossing {
            "未贴合"
        } else {
            "位置重叠"
        };
        let generation = self.snap.screen_generation(&b.id);
        let (action, resp) = ui
            .row()
            .px(12)
            .h(36)
            .gap(10)
            .rounded(12)
            .bg(warn_bg)
            .border(1, warn_border)
            .items_center()
            .children_with_response(|ui| {
                ui.icon(IconName::Unlink).size(15).text_color(warn);
                ui.text(format!("{} {reason}，鼠标暂时无法滑入", b.id))
                    .text_sm()
                    .text_color(warn)
                    .truncate()
                    .tooltip(&b.id);
                if let Some(place) = nearest_placement(&self.snap, boxes, reachable, det_idx)
                    && let Some(gen_id) = generation
                {
                    let clicked = ui.key(("detached_recover", b.id.as_str(), gen_id), |ui| {
                        ui.button(place.label)
                            .outline()
                            .small()
                            .tooltip(format!("将「{}」{}", b.id, place.label))
                            .clicked()
                    });
                    if clicked {
                        return Some((gen_id, place.origin));
                    }
                } else {
                    ui.text("拖至蓝线出现即可跨屏").text_sm().muted();
                }
                None
            });
        self.delivery.block(resp.rect());
        if let Some((gen_id, origin)) = action
            && self.snap.screen_generation(&b.id) == Some(gen_id)
        {
            self.send(UiCommand::UpdateDevicePosition {
                device_id: b.id.clone(),
                generation: gen_id,
                origin_x_mm: origin.0,
                origin_y_mm: origin.1,
            });
        }
    }

    fn render_drag_hint_pill(
        &mut self,
        ui: &mut Ui<'_>,
        is_reachable: bool,
        blocked: bool,
    ) {
        let theme = ui.theme();
        let (warn, warn_bg, warn_border) = if theme.is_dark() {
            (
                Color::hex(0xFFC96F),
                Color::hex(0x2E2212),
                Color::hex(0x6E4E1F),
            )
        } else {
            (
                Color::hex(0x995700),
                Color::hex(0xFFF7EA),
                Color::hex(0xF2C785),
            )
        };
        let (hint, icon, ink, bg, border) = if blocked {
            (
                "屏幕重叠，松开后将保持原位",
                IconName::Warning,
                warn,
                warn_bg,
                warn_border,
            )
        } else if is_reachable {
            (
                "已吸附，松开即可跨屏",
                IconName::Sparkle,
                brand_ink(&theme),
                brand_wash(&theme),
                theme.accent.alpha(0.35),
            )
        } else {
            (
                "靠近屏幕边缘自动吸附，沿边可微调对齐",
                IconName::Move,
                theme.foreground,
                theme.surface.alpha(0.95),
                theme.border,
            )
        };
        let ((), resp) = ui
            .row()
            .px(14)
            .h(34)
            .gap(8)
            .rounded(12)
            .bg(bg)
            .border(1, border)
            .items_center()
            .children_with_response(|ui| {
                ui.icon(icon).size(15).text_color(ink);
                ui.text(hint).text_sm().text_color(ink);
            });
        self.delivery.block(resp.rect());
    }

    fn stage_footer(
        &mut self,
        ui: &mut Ui<'_>,
        boxes: &[ScreenBox],
        reachable: &[bool],
        moving: Option<usize>,
        blocked: bool,
    ) {
        let theme = ui.theme();
        let detached = boxes
            .iter()
            .enumerate()
            .filter(|(i, _)| !reachable[*i])
            .max_by_key(|(_, b)| (b.is_selected, !b.accepts_crossing));
        let selected_remote = self
            .selected_peer_id
            .as_deref()
            .and_then(|id| boxes.iter().enumerate().find(|(_, b)| !b.is_local && b.id == id));
        let selected_reachable = selected_remote.filter(|&(idx, _)| reachable[idx]);

        // If a reachable screen is selected while an unrelated screen is detached,
        // keep the selected screen's dock below and surface the unrelated recovery notice at top-left.
        if moving.is_none()
            && selected_reachable.is_some()
            && let Some((det_idx, det_box)) = detached
        {
            ui.row()
                .absolute()
                .top(10)
                .left(12)
                .right(136)
                .items_center()
                .children(|ui| {
                    self.render_detached_recovery_pill(ui, boxes, reachable, det_idx, det_box);
                });
        }

        if moving.is_none()
            && let Some((_, sel)) = selected_reachable
        {
            let (cur_side, _, touching_local) = relative_side_and_align(sel, &boxes[0]);
            if slide_tea_table_edge_conflict(&self.snap, sel, touching_local, cur_side) {
                self.render_slide_edge_conflict_hint(ui);
            }
        }

        ui.row()
            .absolute()
            .inset_x(10)
            .bottom(10)
            .h(38)
            .items_center()
            .justify_center()
            .children(|ui| {
                if let Some(i) = moving {
                    self.render_drag_hint_pill(ui, reachable[i], blocked);
                } else if let Some((sel_idx, sel)) = selected_reachable {
                    self.render_quick_position_dock(ui, boxes, reachable, sel_idx, sel);
                } else if let Some((det_idx, det_box)) = detached {
                    self.render_detached_recovery_pill(ui, boxes, reachable, det_idx, det_box);
                } else {
                    let (icon, hint) = crossing_hint(boxes);
                    let ((), resp) = ui
                        .row()
                        .px(14)
                        .h(34)
                        .gap(8)
                        .rounded(12)
                        .bg(theme.surface.alpha(0.94))
                        .border(1, theme.border)
                        .items_center()
                        .children_with_response(|ui| {
                            ui.icon(icon).size(15).text_color(brand_ink(&theme));
                            ui.text(hint).text_sm();
                            if ui.window_size().0 >= 1020. {
                                ui.text("·").text_sm().muted();
                                ui.text("点选屏幕调方位 · 拖动排列 · 双击切键鼠")
                                    .text_sm()
                                    .muted();
                            }
                        });
                    self.delivery.block(resp.rect());
                }
            });
    }

    fn render_slide_edge_conflict_hint(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        let (warn, warn_bg, warn_border) = if theme.is_dark() {
            (
                Color::hex(0xFFC96F),
                Color::hex(0x2E2212),
                Color::hex(0x6E4E1F),
            )
        } else {
            (
                Color::hex(0x995700),
                Color::hex(0xFFF7EA),
                Color::hex(0xF2C785),
            )
        };
        ui.row()
            .absolute()
            .inset_x(16)
            .bottom(50)
            .h(26)
            .items_center()
            .justify_center()
            .children(|ui| {
                let ((), resp) = ui
                    .row()
                    .px(10)
                    .h(26)
                    .gap(6)
                    .rounded(10)
                    .bg(warn_bg.alpha(0.96))
                    .border(1, warn_border)
                    .items_center()
                    .children_with_response(|ui| {
                        ui.icon(IconName::Warning).size(13).text_color(warn);
                        ui.text("与茶几停靠边相同，建议错开")
                            .text_sm()
                            .text_color(warn);
                    });
                self.delivery.block(resp.rect());
            });
    }

    #[allow(clippy::too_many_lines)]
    fn render_quick_position_dock(
        &mut self,
        ui: &mut Ui<'_>,
        boxes: &[ScreenBox],
        reachable: &[bool],
        sel_idx: usize,
        sel: &ScreenBox,
    ) {
        let Some(generation) = self.snap.screen_generation(&sel.id) else {
            return;
        };
        let theme = ui.theme();
        let local = &boxes[0];
        let (cur_side, cur_align, touching_local) = relative_side_and_align(sel, local);
        let is_lr = matches!(cur_side, RelativeSide::Left | RelativeSide::Right);
        let is_slide = sel.is_slide_screen;
        let is_viewing = sel.is_viewing;
        let is_portable = self.snap.is_portable_mode();
        let active_edge = sel.portal_slot.map_or_else(
            || match cur_side {
                RelativeSide::Left => Edge::Left,
                RelativeSide::Right => Edge::Right,
                RelativeSide::Top => Edge::Top,
                RelativeSide::Bottom => Edge::Bottom,
            },
            |s| s.edge,
        );
        let compact_name_w = if ui.window_size().0 < 1060. { 72. } else { 116. };
        let mut requested: Option<(RelativeSide, EdgeAlign)> = None;
        let mut slide_mode_request: Option<bool> = None;
        let mut portal_slot_request: Option<EdgePortalSlot> = None;
        let mut open_remote = false;
        let mut clear_selection = false;

        // Key the dock by (device_id, generation) so a peer reconnect cancels any held button press.
        let resp = ui.key(("quick_dock", sel.id.as_str(), generation), |ui| {
            let ((), resp) = ui
                .row()
                .px(8)
                .h(36)
                .gap(4)
                .rounded(12)
                .bg(theme.surface.alpha(0.96))
                .border(1, theme.border)
                .items_center()
                .children_with_response(|ui| {
                    ui.icon(sel.icon).size(15).text_color(brand_ink(&theme));
                    ui.row().max_w(compact_name_w).items_center().children(|ui| {
                        ui.text(&sel.id)
                            .text_sm()
                            .font_semibold()
                            .truncate()
                            .tooltip(&sel.id);
                    });
                    ui.text("·").text_sm().muted();

                    for (side, label, icon, tip) in [
                        (RelativeSide::Left, "左", IconName::ArrowLeft, "贴到本机左侧"),
                        (RelativeSide::Right, "右", IconName::ArrowRight, "贴到本机右侧"),
                        (RelativeSide::Top, "上", IconName::ArrowUp, "贴到本机上方"),
                        (RelativeSide::Bottom, "下", IconName::ArrowDown, "贴到本机下方"),
                    ] {
                        let active = touching_local && cur_side == side;
                        let clicked = dock_choice_button(ui, label, Some(icon), active, tip);
                        if clicked {
                            let default_align = match side {
                                RelativeSide::Left | RelativeSide::Right => EdgeAlign::End,
                                RelativeSide::Top | RelativeSide::Bottom => EdgeAlign::Center,
                            };
                            requested = Some((side, default_align));
                        }
                    }

                    ui.text("·").text_sm().muted();

                    if is_slide {
                        let cur_slot = sel
                            .portal_slot
                            .unwrap_or_else(|| EdgePortalSlot::full(active_edge));
                        let (first_half, second_half) =
                            if matches!(active_edge, Edge::Left | Edge::Right) {
                                ("上半边", "下半边")
                            } else {
                                ("左半边", "右半边")
                            };
                        let presets = [
                            ("占满整边", 0.0_f32, 1.0_f32, "占满该侧整条边缘触发滑入"),
                            (first_half, 0.0_f32, 0.5_f32, "分配至该侧前半段（0%–50%）"),
                            (second_half, 0.5_f32, 1.0_f32, "分配至该侧后半段（50%–100%）"),
                        ];
                        for (label, s0, s1, tip) in presets {
                            let active = (cur_slot.start_ratio - s0).abs() <= 0.03
                                && (cur_slot.end_ratio - s1).abs() <= 0.03;
                            if dock_choice_button(ui, label, None, active, tip)
                                && let Some(slot) = EdgePortalSlot::new(active_edge, s0, s1)
                            {
                                portal_slot_request = Some(slot);
                            }
                        }
                    } else {
                        let align_opts = if is_lr {
                            [
                                (EdgeAlign::Start, "顶对齐", "与本机顶边对齐"),
                                (EdgeAlign::Center, "居中", "与本机垂直居中"),
                                (EdgeAlign::End, "底对齐", "与本机底边对齐"),
                            ]
                        } else {
                            [
                                (EdgeAlign::Start, "左对齐", "与本机左边对齐"),
                                (EdgeAlign::Center, "居中", "与本机水平居中"),
                                (EdgeAlign::End, "右对齐", "与本机右边对齐"),
                            ]
                        };
                        for (align, label, tip) in align_opts {
                            let active = touching_local && cur_align == Some(align);
                            if dock_choice_button(ui, label, None, active, tip) {
                                requested = Some((cur_side, align));
                            }
                        }
                    }

                    ui.text("·").text_sm().muted();

                    let is_phone = sel.form == DeviceForm::Phone;
                    if is_portable {
                        ui.badge("随身态自动滑入").primary();
                    } else {
                        if dock_choice_button(
                            ui,
                            "实体邻屏",
                            None,
                            !is_slide,
                            if is_phone {
                                "实体邻屏：鼠标越过蓝线直接控制桌上的实体手机"
                            } else {
                                "实体邻屏：鼠标越过蓝线直接进入对方显示器"
                            },
                        ) {
                            slide_mode_request = Some(false);
                        }
                        if dock_choice_button(
                            ui,
                            if is_phone { "滑出小窗" } else { "滑入本屏" },
                            None,
                            is_slide,
                            if is_phone {
                                "滑出小窗：鼠标推过蓝线从屏边滑出紧凑手机小窗"
                            } else {
                                "滑入本屏：鼠标推过蓝线将对方画面滑入当前屏幕"
                            },
                        ) {
                            slide_mode_request = Some(true);
                        }
                    }

                    ui.text("·").text_sm().muted();

                    let remote_label = match (is_phone, is_viewing) {
                        (true, true) => "回到小窗",
                        (true, false) => "手机小窗",
                        (false, true) => "回到画面",
                        (false, false) => "进入画面",
                    };
                    let remote_icon = if is_phone {
                        IconName::Smartphone
                    } else {
                        IconName::Monitor
                    };
                    let remote_tip = match (is_phone, is_viewing) {
                        (true, true) => "回到当前正在查看的手机小窗",
                        (true, false) => "打开可置顶的独立手机小窗",
                        (false, true) => "回到当前正在查看的远程画面",
                        (false, false) => "进入该设备的远程画面",
                    };
                    if dock_choice_button(
                        ui,
                        remote_label,
                        Some(remote_icon),
                        is_viewing,
                        remote_tip,
                    ) {
                        open_remote = true;
                    }

                    if ui
                        .button("取消选中")
                        .icon(IconName::Close)
                        .icon_only()
                        .ghost()
                        .small()
                        .tooltip("收起快捷位置栏")
                        .clicked()
                    {
                        clear_selection = true;
                    }
                });
            resp
        });
        self.delivery.block(resp.rect());

        if clear_selection {
            self.selected_peer_id = None;
            return;
        }
        if let Some(slot) = portal_slot_request
            && self.snap.screen_generation(&sel.id) == Some(generation)
        {
            self.send(UiCommand::SetPeerPortalSlot {
                device_id: sel.id.clone(),
                slot: Some(slot),
            });
        }
        if let Some(target_slide) = slide_mode_request
            && self.snap.screen_generation(&sel.id) == Some(generation)
            && let Some(cmd) = quick_dock_mode_toggle_command(&sel.id, is_slide, target_slide)
        {
            self.send(cmd);
        }
        if open_remote && self.snap.screen_generation(&sel.id) == Some(generation) {
            self.enter_remote_workspace(&sel.id, None, true);
        }
        if let Some((side, align)) = requested
            && self.snap.screen_generation(&sel.id) == Some(generation)
        {
            if sel.portal_slot.is_some() {
                let next_edge = match side {
                    RelativeSide::Left => Edge::Left,
                    RelativeSide::Right => Edge::Right,
                    RelativeSide::Top => Edge::Top,
                    RelativeSide::Bottom => Edge::Bottom,
                };
                if let Some(cur) = sel.portal_slot
                    && let Some(moved) = EdgePortalSlot::new(next_edge, cur.start_ratio, cur.end_ratio)
                {
                    self.send(UiCommand::SetPeerPortalSlot {
                        device_id: sel.id.clone(),
                        slot: Some(moved),
                    });
                }
            } else {
                self.apply_quick_placement(ui, boxes, reachable, sel_idx, sel, generation, side, align);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_quick_placement(
        &mut self,
        ui: &mut Ui<'_>,
        boxes: &[ScreenBox],
        reachable: &[bool],
        sel_idx: usize,
        sel: &ScreenBox,
        generation: u64,
        side: RelativeSide,
        align: EdgeAlign,
    ) {
        match compute_quick_placement(&self.snap, boxes, reachable, sel_idx, side, align) {
            QuickPlacement::Ok(origin) => {
                self.send(UiCommand::UpdateDevicePosition {
                    device_id: sel.id.clone(),
                    generation,
                    origin_x_mm: origin.0,
                    origin_y_mm: origin.1,
                });
            }
            QuickPlacement::WouldDisconnect(lost) => {
                ui.toast(format!(
                    "移动「{}」会断开「{}」的跨屏连接，请先调整外侧屏幕或直接拖动",
                    sel.id,
                    lost.join("、")
                ))
                .warning();
            }
            QuickPlacement::Occupied => {
                ui.toast("该方向已有其他屏幕占满，请直接拖动微调").warning();
            }
        }
    }
}

fn seam_pill_theme(theme: &Theme, is_slide: bool) -> Theme {
    if is_slide {
        return Theme {
            control_height_sm: 28.0,
            radius: 14.0,
            surface: Color::hex(0x284EF5),
            muted: Color::hex(0x2144DD),
            border_strong: Color::hex(0x1737C7),
            foreground: Color::hex(0xFFFFFF),
            ..*theme
        };
    }
    let dark = theme.is_dark();
    Theme {
        control_height_sm: 28.0,
        radius: 14.0,
        surface: if dark {
            Color::hex(0x1D2535)
        } else {
            Color::hex(0xFFFFFF)
        },
        muted: if dark {
            Color::hex(0x283550)
        } else {
            Color::hex(0xEEF3FF)
        },
        border_strong: Color::hex(0x284EF5).alpha(if dark { 0.55 } else { 0.36 }),
        foreground: if dark {
            Color::hex(0x8BB2FF)
        } else {
            Color::hex(0x284EF5)
        },
        ..*theme
    }
}

fn quick_dock_mode_toggle_command(
    device_id: &str,
    current_is_slide: bool,
    target_is_slide: bool,
) -> Option<UiCommand> {
    (current_is_slide != target_is_slide).then(|| UiCommand::SetPeerSlideMode {
        device_id: device_id.to_owned(),
        enabled: target_is_slide,
    })
}

fn relative_side_matches_edge(side: RelativeSide, edge: Edge) -> bool {
    matches!(
        (side, edge),
        (RelativeSide::Left, Edge::Left)
            | (RelativeSide::Right, Edge::Right)
            | (RelativeSide::Top, Edge::Top)
            | (RelativeSide::Bottom, Edge::Bottom)
    )
}

fn slide_tea_table_edge_conflict(
    snap: &AppSnapshot,
    sel: &ScreenBox,
    touching_local: bool,
    cur_side: RelativeSide,
) -> bool {
    sel.is_slide_screen
        && touching_local
        && snap
            .automatic_drawer_edge()
            .is_some_and(|edge| relative_side_matches_edge(cur_side, edge))
}

fn dock_choice_button(
    ui: &mut Ui<'_>,
    label: &str,
    icon: Option<IconName>,
    active: bool,
    tooltip: &str,
) -> bool {
    let theme = ui.theme();
    if active {
        let mut clicked = false;
        ui.with_theme(
            Theme {
                secondary: brand_wash(&theme),
                secondary_foreground: brand_ink(&theme),
                foreground: brand_ink(&theme),
                ..theme
            },
            |ui| {
                let b = ui.button(label).small().tooltip(tooltip);
                let b = if let Some(ic) = icon { b.icon(ic) } else { b };
                clicked = b.clicked();
            },
        );
        clicked
    } else {
        let b = ui.button(label).ghost().small().tooltip(tooltip);
        let b = if let Some(ic) = icon { b.icon(ic) } else { b };
        b.clicked()
    }
}

fn relative_side_and_align(
    peer: &ScreenBox,
    local: &ScreenBox,
) -> (RelativeSide, Option<EdgeAlign>, bool) {
    let (lx0, ly0) = local.origin_mm;
    let (lw, lh) = local.size_mm;
    let (lx1, ly1) = (lx0 + lw, ly0 + lh);
    let (px0, py0) = peer.origin_mm;
    let (pw, ph) = peer.size_mm;
    let (px1, py1) = (px0 + pw, py0 + ph);

    let touching = boxes_touch_mm(local, peer);
    let side = if touching && (px0 - lx1).abs() <= SEAM_EPSILON_MM {
        RelativeSide::Right
    } else if touching && (px1 - lx0).abs() <= SEAM_EPSILON_MM {
        RelativeSide::Left
    } else if touching && (py0 - ly1).abs() <= SEAM_EPSILON_MM {
        RelativeSide::Bottom
    } else if touching && (py1 - ly0).abs() <= SEAM_EPSILON_MM {
        RelativeSide::Top
    } else {
        let dx = (px0 + pw * 0.5) - (lx0 + lw * 0.5);
        let dy = (py0 + ph * 0.5) - (ly0 + lh * 0.5);
        if dx.abs() >= dy.abs() {
            if dx >= 0. {
                RelativeSide::Right
            } else {
                RelativeSide::Left
            }
        } else if dy >= 0. {
            RelativeSide::Bottom
        } else {
            RelativeSide::Top
        }
    };

    let (d_start, d_center, d_end) = match side {
        RelativeSide::Left | RelativeSide::Right => (
            (py0 - ly0).abs(),
            ((py0 + ph * 0.5) - (ly0 + lh * 0.5)).abs(),
            (py1 - ly1).abs(),
        ),
        RelativeSide::Top | RelativeSide::Bottom => (
            (px0 - lx0).abs(),
            ((px0 + pw * 0.5) - (lx0 + lw * 0.5)).abs(),
            (px1 - lx1).abs(),
        ),
    };
    let align = [
        (d_end, EdgeAlign::End),
        (d_start, EdgeAlign::Start),
        (d_center, EdgeAlign::Center),
    ]
    .into_iter()
    .min_by(|a, b| a.0.total_cmp(&b.0))
    .filter(|(dist, _)| *dist <= SEAM_EPSILON_MM)
    .map(|(_, a)| a);

    (side, align, touching)
}

fn place_against(
    anchor: &ScreenBox,
    target_size: Point,
    side: RelativeSide,
    align: EdgeAlign,
) -> Point {
    let (ax, ay) = anchor.origin_mm;
    let (aw, ah) = anchor.size_mm;
    let (tw, th) = target_size;
    match side {
        RelativeSide::Right => (
            ax + aw,
            match align {
                EdgeAlign::Start => ay,
                EdgeAlign::Center => ay + (ah - th) * 0.5,
                EdgeAlign::End => ay + ah - th,
            },
        ),
        RelativeSide::Left => (
            ax - tw,
            match align {
                EdgeAlign::Start => ay,
                EdgeAlign::Center => ay + (ah - th) * 0.5,
                EdgeAlign::End => ay + ah - th,
            },
        ),
        RelativeSide::Top => (
            match align {
                EdgeAlign::Start => ax,
                EdgeAlign::Center => ax + (aw - tw) * 0.5,
                EdgeAlign::End => ax + aw - tw,
            },
            ay - th,
        ),
        RelativeSide::Bottom => (
            match align {
                EdgeAlign::Start => ax,
                EdgeAlign::Center => ax + (aw - tw) * 0.5,
                EdgeAlign::End => ax + aw - tw,
            },
            ay + ah,
        ),
    }
}

fn reachable_with_override(
    boxes: &[ScreenBox],
    target_idx: usize,
    override_pos: Option<Point>,
) -> Vec<bool> {
    let mut visited = vec![false; boxes.len()];
    if boxes.is_empty() {
        return visited;
    }
    let geom = |i: usize| -> Option<Point> {
        if i == target_idx {
            override_pos
        } else if i == 0 || boxes[i].accepts_crossing {
            Some(boxes[i].origin_mm)
        } else {
            None
        }
    };
    visited[0] = true;
    let mut queue = vec![0usize];
    while let Some(cur) = queue.pop() {
        let Some(co) = geom(cur) else {
            continue;
        };
        for (next, seen) in visited.iter_mut().enumerate() {
            if *seen {
                continue;
            }
            if let Some(no) = geom(next)
                && boxes[cur].touches_at(co, &boxes[next], no)
            {
                *seen = true;
                queue.push(next);
            }
        }
    }
    visited
}

#[derive(Debug, Clone, PartialEq)]
enum QuickPlacement {
    Ok(Point),
    WouldDisconnect(Vec<String>),
    Occupied,
}

fn compute_quick_placement(
    snap: &AppSnapshot,
    boxes: &[ScreenBox],
    before_reach: &[bool],
    target_idx: usize,
    side: RelativeSide,
    align: EdgeAlign,
) -> QuickPlacement {
    let local = &boxes[0];
    let target = &boxes[target_idx];
    let ideal = place_against(local, target.size_mm, side, align);
    let lost_screens = |cand: Point| -> Option<Vec<String>> {
        if overlaps(snap, &target.id, cand) {
            return None;
        }
        let after = reachable_with_override(boxes, target_idx, Some(cand));
        if !after[target_idx] {
            return None;
        }
        let lost: Vec<String> = before_reach
            .iter()
            .enumerate()
            .filter(|&(i, &was_ok)| was_ok && !after[i])
            .map(|(i, _)| boxes[i].id.clone())
            .collect();
        Some(lost)
    };

    let mut disconnected_fallback: Option<Vec<String>> = None;
    if let Some(lost) = lost_screens(ideal) {
        if lost.is_empty() {
            return QuickPlacement::Ok(ideal);
        }
        disconnected_fallback = Some(lost);
    }

    // Generate physically reachable placements touching anchors on the requested side,
    // excluding `target_idx` itself when computing which anchors remain reachable from local.
    let anchor_reach = reachable_with_override(boxes, target_idx, None);
    let (lx0, ly0) = local.origin_mm;
    let (lw, lh) = local.size_mm;
    let (tw, th) = target.size_mm;
    let on_requested_side = |c: Point| match side {
        RelativeSide::Right => c.0 >= lx0 + lw - SEAM_EPSILON_MM,
        RelativeSide::Left => c.0 + tw <= lx0 + SEAM_EPSILON_MM,
        RelativeSide::Top => c.1 + th <= ly0 + SEAM_EPSILON_MM,
        RelativeSide::Bottom => c.1 >= ly0 + lh - SEAM_EPSILON_MM,
    };

    let mut best: Option<(f32, Point)> = None;
    for (i, anchor) in boxes.iter().enumerate() {
        if i == target_idx || !anchor_reach[i] {
            continue;
        }
        let ideal_cross = match side {
            RelativeSide::Right => (anchor.origin_mm.0 + anchor.size_mm.0, ideal.1),
            RelativeSide::Left => (anchor.origin_mm.0 - tw, ideal.1),
            RelativeSide::Top => (ideal.0, anchor.origin_mm.1 - th),
            RelativeSide::Bottom => (ideal.0, anchor.origin_mm.1 + anchor.size_mm.1),
        };
        let candidates = [
            ideal_cross,
            place_against(anchor, target.size_mm, side, align),
            place_against(anchor, target.size_mm, side, EdgeAlign::End),
            place_against(anchor, target.size_mm, side, EdgeAlign::Center),
            place_against(anchor, target.size_mm, side, EdgeAlign::Start),
        ];
        for cand in candidates {
            if !on_requested_side(cand) {
                continue;
            }
            if let Some(lost) = lost_screens(cand) {
                if lost.is_empty() {
                    let dist = (cand.0 - ideal.0).hypot(cand.1 - ideal.1);
                    if best.is_none_or(|(best_d, _)| dist < best_d) {
                        best = Some((dist, cand));
                    }
                } else if disconnected_fallback.is_none() {
                    disconnected_fallback = Some(lost);
                }
            }
        }
    }
    if let Some((_, cand)) = best {
        QuickPlacement::Ok(cand)
    } else if let Some(lost) = disconnected_fallback {
        QuickPlacement::WouldDisconnect(lost)
    } else {
        QuickPlacement::Occupied
    }
}

fn crossing_hint(boxes: &[ScreenBox]) -> (IconName, &'static str) {
    if boxes.len() > 1 && boxes[1..].iter().all(|b| b.screen_off) {
        return (IconName::Moon, "对方屏幕已息屏，亮屏后即可滑入");
    }
    if let [a, b] = boxes
        && (a.is_focused || b.is_focused)
    {
        let (from, to) = if a.is_focused { (a, b) } else { (b, a) };
        let slide = slide_seam_direction(a, b).is_some();
        let entering_slide = slide && to.is_slide_screen;
        let exiting_slide = slide && from.is_slide_screen;
        if (from.origin_mm.0 + from.size_mm.0 - to.origin_mm.0).abs() <= SEAM_EPSILON_MM {
            return (
                IconName::ArrowRight,
                if entering_slide {
                    "向右滑过双轨蓝线即可滑入画面"
                } else if exiting_slide {
                    "向右滑过双轨蓝线即可返回本机"
                } else {
                    "向右滑过蓝线即可跨屏"
                },
            );
        }
        if (to.origin_mm.0 + to.size_mm.0 - from.origin_mm.0).abs() <= SEAM_EPSILON_MM {
            return (
                IconName::ArrowLeft,
                if entering_slide {
                    "向左滑过双轨蓝线即可滑入画面"
                } else if exiting_slide {
                    "向左滑过双轨蓝线即可返回本机"
                } else {
                    "向左滑过蓝线即可跨屏"
                },
            );
        }
        if from.origin_mm.1 < to.origin_mm.1 {
            return (
                IconName::ArrowDown,
                if entering_slide {
                    "向下滑过双轨蓝线即可滑入画面"
                } else if exiting_slide {
                    "向下滑过双轨蓝线即可返回本机"
                } else {
                    "向下滑过蓝线即可跨屏"
                },
            );
        }
        return (
            IconName::ArrowUp,
            if entering_slide {
                "向上滑过双轨蓝线即可滑入画面"
            } else if exiting_slide {
                "向上滑过双轨蓝线即可返回本机"
            } else {
                "向上滑过蓝线即可跨屏"
            },
        );
    }
    if boxes.iter().any(|b| b.is_slide_screen) {
        return (IconName::Layers, "滑过蓝线跨屏 · 双轨蓝线可滑入画面");
    }
    (IconName::ArrowLeftRight, "滑过蓝线即可跨屏")
}

struct Placement {
    label: &'static str,
    origin: Point,
}

fn overlaps(snap: &AppSnapshot, id: &str, origin: Point) -> bool {
    snap.screen_position_overlaps(id, origin)
}

#[derive(Debug)]
enum StageDragOutcome {
    Blocked,
    Commit(Vec<UiCommand>),
}

fn rect_overlaps_mm(a_origin: Point, a_size: Point, b_origin: Point, b_size: Point) -> bool {
    let eps = 0.01_f32;
    (a_origin.0 + eps < b_origin.0 + b_size.0)
        && (a_origin.0 + a_size.0 - eps > b_origin.0)
        && (a_origin.1 + eps < b_origin.1 + b_size.1)
        && (a_origin.1 + a_size.1 - eps > b_origin.1)
}

fn axis_center_for_edge(edge: Edge, origin: Point, size: Point) -> f32 {
    match edge {
        Edge::Left | Edge::Right => origin.1 + size.1 * 0.5,
        Edge::Top | Edge::Bottom => origin.0 + size.0 * 0.5,
    }
}

fn rebalance_remaining_portal_edge(
    boxes: &[ScreenBox],
    edge: Edge,
    exclude_id: &str,
    commands: &mut Vec<UiCommand>,
) {
    let mut remaining: Vec<(&str, f32)> = boxes
        .iter()
        .skip(1)
        .filter(|b| b.id != exclude_id && b.is_slide_screen)
        .filter_map(|b| {
            let slot = b.portal_slot.filter(|s| s.edge == edge)?;
            Some((b.id.as_str(), slot.start_ratio))
        })
        .collect();
    if remaining.is_empty() {
        return;
    }
    remaining.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(b.0)));
    let splits = EdgePortalSlot::split_even(edge, remaining.len());
    for ((peer_id, _), slot) in remaining.into_iter().zip(splits) {
        commands.push(UiCommand::SetPeerPortalSlot {
            device_id: peer_id.to_owned(),
            slot: Some(slot),
        });
    }
}

/// Plans the exact commands emitted when dropping `device_id` at `live_mm` on the 2D workspace
/// stage:
/// - Dragging a 2nd/3rd/4th `SlideScreen` peer onto an edge occupied by `SlideScreen` peer(s)
///   (whether already portal-slotted or overlapping) splits that edge evenly via
///   `EdgePortalSlot::split_even(..., N)`.
/// - Dragging an existing portal-slotted peer to a different/free edge or detached position
///   explicitly clears its `portal_slot` (`None`) before updating its millimeter position so it
///   never snaps back, and rebalances any remaining portal peers left on its old edge.
fn plan_stage_drag_drop(
    snap: &AppSnapshot,
    boxes: &[ScreenBox],
    device_id: &str,
    generation: u64,
    live_mm: Point,
) -> StageDragOutcome {
    let Some(local) = boxes.first() else {
        return StageDragOutcome::Blocked;
    };
    let Some(moving_box) = boxes.iter().find(|b| !b.is_local && b.id == device_id) else {
        return StageDragOutcome::Blocked;
    };

    if rect_overlaps_mm(live_mm, moving_box.size_mm, local.origin_mm, local.size_mm) {
        return StageDragOutcome::Blocked;
    }

    let is_slide = snap.is_slide_screen(device_id) || moving_box.is_slide_screen;
    let mut preview_box = moving_box.clone();
    preview_box.origin_mm = live_mm;
    let (side, _, touching_local) = relative_side_and_align(&preview_box, local);
    let target_edge = match side {
        RelativeSide::Left => Edge::Left,
        RelativeSide::Right => Edge::Right,
        RelativeSide::Top => Edge::Top,
        RelativeSide::Bottom => Edge::Bottom,
    };

    if is_slide && touching_local {
        let same_edge_peers: Vec<&ScreenBox> = boxes
            .iter()
            .skip(1)
            .filter(|b| {
                b.id != device_id && b.is_slide_screen && {
                    let (s, _, tl) = relative_side_and_align(b, local);
                    b.portal_slot.is_some_and(|ps| ps.edge == target_edge)
                        || (tl && relative_side_matches_edge(s, target_edge))
                }
            })
            .collect();

        let overlaps_unrelated = boxes.iter().skip(1).any(|other| {
            if other.id == device_id || same_edge_peers.iter().any(|p| p.id == other.id) {
                return false;
            }
            rect_overlaps_mm(live_mm, moving_box.size_mm, other.origin_mm, other.size_mm)
        });
        if overlaps_unrelated {
            return StageDragOutcome::Blocked;
        }

        let edge_already_slotted = same_edge_peers.iter().any(|b| b.portal_slot.is_some());
        let overlaps_same_edge = same_edge_peers.iter().any(|other| {
            rect_overlaps_mm(live_mm, moving_box.size_mm, other.origin_mm, other.size_mm)
        });
        if !same_edge_peers.is_empty() && (edge_already_slotted || overlaps_same_edge) {
            if same_edge_peers.len() >= 4 {
                return StageDragOutcome::Blocked;
            }
            let mut ordered: Vec<(String, f32)> = same_edge_peers
                .iter()
                .map(|b| {
                    let key = axis_center_for_edge(target_edge, b.origin_mm, b.size_mm);
                    (b.id.clone(), key)
                })
                .collect();
            ordered.push((
                device_id.to_owned(),
                axis_center_for_edge(target_edge, live_mm, moving_box.size_mm),
            ));
            ordered.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

            let mut cmds = Vec::new();
            let splits = EdgePortalSlot::split_even(target_edge, ordered.len());
            for ((peer_id, _), slot) in ordered.into_iter().zip(splits) {
                cmds.push(UiCommand::SetPeerPortalSlot {
                    device_id: peer_id,
                    slot: Some(slot),
                });
            }
            if let Some(old_slot) = moving_box.portal_slot
                && old_slot.edge != target_edge
            {
                rebalance_remaining_portal_edge(boxes, old_slot.edge, device_id, &mut cmds);
            }
            return StageDragOutcome::Commit(cmds);
        }
    }

    if overlaps(snap, device_id, live_mm) {
        return StageDragOutcome::Blocked;
    }

    let mut cmds = Vec::new();
    if let Some(old_slot) = moving_box.portal_slot {
        cmds.push(UiCommand::SetPeerPortalSlot {
            device_id: device_id.to_owned(),
            slot: None,
        });
        rebalance_remaining_portal_edge(boxes, old_slot.edge, device_id, &mut cmds);
    }
    cmds.push(UiCommand::UpdateDevicePosition {
        device_id: device_id.to_owned(),
        generation,
        origin_x_mm: live_mm.0,
        origin_y_mm: live_mm.1,
    });
    StageDragOutcome::Commit(cmds)
}

fn nearest_placement(
    snap: &AppSnapshot,
    boxes: &[ScreenBox],
    reachable: &[bool],
    index: usize,
) -> Option<Placement> {
    let target = &boxes[index];
    let (x, y) = target.origin_mm;
    let (w, h) = target.size_mm;
    let mut choices = Vec::new();
    for (index_anchor, anchor) in boxes
        .iter()
        .enumerate()
        .filter(|(index_anchor, _)| reachable[*index_anchor])
    {
        let (ax, ay) = anchor.origin_mm;
        let (aw, ah) = anchor.size_mm;
        let cx = ax + (aw - w) * 0.5;
        let cy = ay + (ah - h) * 0.5;
        for (label, origin) in [
            ("贴到本机右侧", (ax + aw, cy)),
            ("贴到本机左侧", (ax - w, cy)),
            ("贴到本机上方", (cx, ay - h)),
            ("贴到本机下方", (cx, ay + ah)),
        ] {
            if !overlaps(snap, &target.id, origin) && target.touches_at(origin, anchor, anchor.origin_mm) {
                choices.push(Placement {
                    label: if index_anchor == 0 {
                        label
                    } else {
                        "贴到相邻屏幕"
                    },
                    origin,
                });
            }
        }
    }
    let distance = |p: &Placement| (p.origin.0 - x).hypot(p.origin.1 - y);
    choices
        .into_iter()
        .min_by(|a, b| distance(a).total_cmp(&distance(b)))
}

struct GhostSlot {
    origin: Point,
    size: Point,
    near: bool,
}

fn compute_ghost_slots(
    snap: &AppSnapshot,
    boxes: &[ScreenBox],
    reachable: &[bool],
    moving_idx: usize,
) -> Vec<GhostSlot> {
    let mb = &boxes[moving_idx];
    let m_cx = mb.origin_mm.0 + mb.size_mm.0 * 0.5;
    let m_cy = mb.origin_mm.1 + mb.size_mm.1 * 0.5;

    // Pick the single nearest reachable anchor so ghost slots stay clean and never stack wildly.
    let Some(anchor) = boxes
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != moving_idx && reachable[i])
        .min_by(|(_, a), (_, b)| {
            let da = (a.origin_mm.0 + a.size_mm.0 * 0.5 - m_cx)
                .hypot(a.origin_mm.1 + a.size_mm.1 * 0.5 - m_cy);
            let db = (b.origin_mm.0 + b.size_mm.0 * 0.5 - m_cx)
                .hypot(b.origin_mm.1 + b.size_mm.1 * 0.5 - m_cy);
            da.total_cmp(&db)
        })
        .map(|(_, a)| a)
    else {
        return Vec::new();
    };

    let (ax, ay) = anchor.origin_mm;
    let (aw, ah) = anchor.size_mm;
    let (mw, mh) = mb.size_mm;
    let cands = [
        (ax + aw, ay + ah - mh),
        (ax - mw, ay + ah - mh),
        (ax + (aw - mw) * 0.5, ay - mh),
        (ax + (aw - mw) * 0.5, ay + ah),
    ];

    let mut out = Vec::new();
    for origin in cands {
        if !overlaps(snap, &mb.id, origin) && mb.touches_at(origin, anchor, anchor.origin_mm) {
            let dist = (origin.0 - mb.origin_mm.0).hypot(origin.1 - mb.origin_mm.1);
            out.push(GhostSlot {
                origin,
                size: mb.size_mm,
                near: dist < 40.0,
            });
        }
    }
    out
}

#[derive(Clone, Copy)]
struct ScreenPaintFlags {
    detached: bool,
    blocked: bool,
    bottom_touching: bool,
    top_seam_btn: bool,
    bottom_seam_btn: bool,
}

fn seam_button_allowed(a: Rect, b: Rect, vertical: bool) -> bool {
    if vertical {
        a.w >= 46.0 && b.w >= 46.0
    } else {
        a.h >= 52.0 && b.h >= 52.0
    }
}

fn paint_stage_backdrop(p: &mut Painter<'_>, w: f32, h: f32) {
    let theme = *p.theme();
    let dark = theme.is_dark();
    p.opaque();

    let bg_stops = if dark {
        [
            ColorStop::new(Color::hex(0x141A24), 0.0),
            ColorStop::new(Color::hex(0x10151E), 1.0),
        ]
    } else {
        [
            ColorStop::new(Color::hex(0xFBFCFF), 0.0),
            ColorStop::new(Color::hex(0xF3F7FE), 1.0),
        ]
    };
    p.fill_gradient(
        Rect::new(0., 0., w, h),
        18.,
        GradientShape::Linear(172.),
        &bg_stops,
    );
    if !dark {
        let side = w.max(h) * 0.92;
        p.fill_gradient(
            Rect::new((w - side) * 0.5, (h - side) * 0.5, side, side),
            side * 0.5,
            GradientShape::Radial,
            &[
                ColorStop::new(Color::hex(0x7DA8FF).alpha(0.11), 0.0),
                ColorStop::new(Color::hex(0x7DA8FF).alpha(0.03), 0.55),
                ColorStop::new(Color::hex(0x7DA8FF).alpha(0.0), 1.0),
            ],
        );
    }

    let dot = theme.muted_foreground.alpha(if dark { 0.14 } else { 0.22 });
    let mut gy = 16.;
    while gy < h - 8. {
        let mut gx = 16.;
        while gx < w - 8. {
            p.rounded(Rect::new(gx, gy, 1.6, 1.6), 0.8, dot);
            gx += 22.;
        }
        gy += 22.;
    }

    let mut border_path = Path::new();
    add_rounded_rect(&mut border_path, Rect::new(0.5, 0.5, w - 1., h - 1.), 17.5);
    p.stroke_path(&border_path, StrokeStyle::new(1.0), theme.border);
}

fn paint_ghost_slots(
    p: &mut Painter<'_>,
    view: Transform,
    ghost_slots: &[GhostSlot],
    snapped_valid: bool,
    blocked: bool,
) {
    let dashes = [5.0, 4.0];
    for slot in ghost_slots {
        let sr = view.mm_rect(slot.origin, slot.size);
        let alpha = if slot.near && !blocked {
            0.85
        } else if snapped_valid {
            0.24
        } else {
            0.42
        };
        let fill = Color::hex(0x284EF5).alpha(if slot.near && !blocked { 0.10 } else { 0.035 });
        let r = 9.0_f32.min(sr.w * 0.2).min(sr.h * 0.2);
        p.rounded(sr, r, fill);
        let mut path = Path::new();
        add_rounded_rect(&mut path, sr, r);
        let style = if slot.near && !blocked {
            StrokeStyle::new(1.8)
        } else {
            StrokeStyle::new(1.3).cap(LineCap::Round).dash(&dashes, 0.0)
        };
        p.stroke_path(&path, style, Color::hex(0x284EF5).alpha(alpha));
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
fn paint_stage(
    p: &mut Painter<'_>,
    boxes: &[ScreenBox],
    reachable: &[bool],
    view: Transform,
    moving: Option<&ScreenBox>,
    blocked: bool,
    ghost_slots: &[GhostSlot],
    guides: &[SnapGuide],
) -> (Vec<SeamMidpoint>, Vec<PortalResizeHandle>) {
    let (w, h) = p.size();
    paint_stage_backdrop(p, w, h);

    let dragging = |i: usize| moving.is_some_and(|b| boxes[i].id == b.id);
    let rects: Vec<_> = boxes.iter().map(|b| view.rect(b)).collect();
    let union = reachable_union_rect(&rects, reachable);

    let mut bottom_touching = vec![false; boxes.len()];
    let mut top_seam_btn = vec![false; boxes.len()];
    let mut bottom_seam_btn = vec![false; boxes.len()];
    let mut touching_pairs = Vec::new();
    for i in 0..boxes.len() {
        for j in i + 1..boxes.len() {
            let preview = dragging(i) || dragging(j);
            if boxes[i].id != boxes[j].id
                && reachable[i]
                && reachable[j]
                && !(preview && blocked)
                && boxes_touch_mm(&boxes[i], &boxes[j])
            {
                let (ai, aj) = (&boxes[i], &boxes[j]);
                let awake = preview || !(ai.screen_off || aj.screen_off);
                let has_h_btn =
                    awake && moving.is_none() && seam_button_allowed(rects[i], rects[j], false);
                if (aj.origin_mm.1 - (ai.origin_mm.1 + ai.size_mm.1)).abs() <= SEAM_EPSILON_MM {
                    bottom_touching[i] = true;
                    if has_h_btn {
                        bottom_seam_btn[i] = true;
                        top_seam_btn[j] = true;
                    }
                } else if (ai.origin_mm.1 - (aj.origin_mm.1 + aj.size_mm.1)).abs()
                    <= SEAM_EPSILON_MM
                {
                    bottom_touching[j] = true;
                    if has_h_btn {
                        top_seam_btn[i] = true;
                        bottom_seam_btn[j] = true;
                    }
                }
                if awake {
                    touching_pairs.push((i, j, preview));
                }
            }
        }
    }

    if moving.is_some() {
        let attached = (0..boxes.len()).any(|i| dragging(i) && reachable[i]);
        paint_ghost_slots(p, view, ghost_slots, !blocked && attached, blocked);
    }

    // Chain Bridge-Collapse visual: draw subtle cobalt dashed connector from local to any bridged peer
    // across an offline intermediate node.
    if !boxes.is_empty() {
        let local_r = rects[0];
        for (i, b) in boxes.iter().enumerate().skip(1) {
            if b.is_bridged
                && reachable[i]
                && !boxes_touch_mm(&boxes[0], b)
            {
                paint_bridged_connector(p, local_r, rects[i], b.seam_edge);
            }
        }
    }

    for i in (0..boxes.len())
        .filter(|&i| !dragging(i))
        .chain((0..boxes.len()).filter(|&i| dragging(i)))
    {
        let flags = ScreenPaintFlags {
            detached: !reachable[i],
            blocked: blocked && dragging(i),
            bottom_touching: bottom_touching[i],
            top_seam_btn: top_seam_btn[i],
            bottom_seam_btn: bottom_seam_btn[i],
        };
        paint_screen(p, &boxes[i], rects[i], union, flags);
    }

    if let Some(mi) = moving
        && !blocked
    {
        paint_snap_guides(p, mi, view, guides);
    }

    let mut midpoints = Vec::new();
    for (i, j, preview) in touching_pairs {
        if let Some(mid) = draw_touching_seam(
            p,
            &boxes[i],
            &boxes[j],
            rects[i],
            rects[j],
            preview,
            moving.is_some(),
        ) {
            midpoints.push(mid);
        }
    }

    // Proportional edge portal divider ticks & resize handles on local edges.
    let mut portal_handles = Vec::new();
    if !boxes.is_empty() && moving.is_none() {
        let local_r = rects[0];
        for b in boxes.iter().skip(1) {
            if b.is_slide_screen
                && let Some(slot) = b.portal_slot
            {
                let mut emit_handle = |ratio: f32, is_start: bool| {
                    let center = match slot.edge {
                        Edge::Left => (local_r.x, local_r.y + local_r.h * ratio),
                        Edge::Right => (local_r.x + local_r.w, local_r.y + local_r.h * ratio),
                        Edge::Top => (local_r.x + local_r.w * ratio, local_r.y),
                        Edge::Bottom => (local_r.x + local_r.w * ratio, local_r.y + local_r.h),
                    };
                    // Crisp portal boundary divider knob
                    p.rounded(
                        Rect::new(center.0 - 5.5, center.1 - 5.5, 11.0, 11.0),
                        5.5,
                        Color::hex(0xFFFFFF).alpha(0.95),
                    );
                    p.rounded(
                        Rect::new(center.0 - 3.5, center.1 - 3.5, 7.0, 7.0),
                        3.5,
                        Color::hex(0x284EF5),
                    );
                    portal_handles.push(PortalResizeHandle {
                        device_id: b.id.clone(),
                        generation: b.generation,
                        edge: slot.edge,
                        is_start,
                        slot,
                        center,
                    });
                };
                if slot.start_ratio > 0.01 {
                    emit_handle(slot.start_ratio, true);
                }
                if slot.end_ratio < 0.99 {
                    emit_handle(slot.end_ratio, false);
                }
            }
        }
    }

    (midpoints, portal_handles)
}

fn paint_bridged_connector(p: &mut Painter<'_>, local: Rect, peer: Rect, edge: Option<Edge>) {
    let (start, end) = match edge {
        Some(Edge::Right) => (
            (local.x + local.w, local.y + local.h * 0.5),
            (peer.x, peer.y + peer.h * 0.5),
        ),
        Some(Edge::Left) => (
            (local.x, local.y + local.h * 0.5),
            (peer.x + peer.w, peer.y + peer.h * 0.5),
        ),
        Some(Edge::Bottom) => (
            (local.x + local.w * 0.5, local.y + local.h),
            (peer.x + peer.w * 0.5, peer.y),
        ),
        Some(Edge::Top) => (
            (local.x + local.w * 0.5, local.y),
            (peer.x + peer.w * 0.5, peer.y + peer.h),
        ),
        None => (
            (local.x + local.w * 0.5, local.y + local.h * 0.5),
            (peer.x + peer.w * 0.5, peer.y + peer.h * 0.5),
        ),
    };
    let mut path = Path::new();
    path.move_to(start.0, start.1).line_to(end.0, end.1);
    let dashes = [6.0, 4.0];
    p.stroke_path(
        &path,
        StrokeStyle::new(6.0).cap(LineCap::Round).dash(&dashes, 0.0),
        Color::hex(0x4E7CFF).alpha(0.24),
    );
    p.stroke_path(
        &path,
        StrokeStyle::new(2.2).cap(LineCap::Round).dash(&dashes, 0.0),
        Color::hex(0x284EF5).alpha(0.84),
    );
    let mx = start.0.midpoint(end.0);
    let my = start.1.midpoint(end.1);
    p.rounded(
        Rect::new(mx - 14.0, my - 9.0, 28.0, 18.0),
        9.0,
        Color::hex(0xE9EEFF).alpha(0.95),
    );
    p.text(
        Font::ui(9.5).bold(),
        (mx - 11.0, my - 6.0),
        "桥接",
        Color::hex(0x284EF5),
    );
}

fn reachable_union_rect(rects: &[Rect], reachable: &[bool]) -> Rect {
    let mut x0 = f32::INFINITY;
    let mut y0 = f32::INFINITY;
    let mut x1 = f32::NEG_INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    for (r, &ok) in rects.iter().zip(reachable) {
        if ok {
            x0 = x0.min(r.x);
            y0 = y0.min(r.y);
            x1 = x1.max(r.x + r.w);
            y1 = y1.max(r.y + r.h);
        }
    }
    if !x0.is_finite() {
        return rects.first().copied().unwrap_or(Rect::new(0., 0., 200., 120.));
    }
    Rect::new(x0, y0, (x1 - x0).max(1.), (y1 - y0).max(1.))
}

fn add_rounded_rect(path: &mut Path, r: Rect, radius: f32) {
    let rad = radius.min(r.w * 0.5).min(r.h * 0.5).max(0.0);
    let x0 = r.x;
    let y0 = r.y;
    let x1 = r.x + r.w;
    let y1 = r.y + r.h;
    path.move_to(x0 + rad, y0)
        .line_to(x1 - rad, y0)
        .quad_to(x1, y0, x1, y0 + rad)
        .line_to(x1, y1 - rad)
        .quad_to(x1, y1, x1 - rad, y1)
        .line_to(x0 + rad, y1)
        .quad_to(x0, y1, x0, y1 - rad)
        .line_to(x0, y0 + rad)
        .quad_to(x0, y0, x0 + rad, y0)
        .close();
}

#[allow(clippy::too_many_lines)]
fn paint_screen(
    p: &mut Painter<'_>,
    screen: &ScreenBox,
    rect: Rect,
    union: Rect,
    flags: ScreenPaintFlags,
) {
    let ScreenPaintFlags {
        detached,
        blocked,
        bottom_touching,
        top_seam_btn,
        bottom_seam_btn,
    } = flags;
    let theme = *p.theme();
    let dark = theme.is_dark();
    let blue = Color::hex(0x284EF5);
    let amber = Color::hex(0xE08A1E);

    let radius = match screen.form {
        DeviceForm::Phone => 13.0_f32.min(rect.w * 0.28).min(rect.h * 0.16),
        DeviceForm::Laptop => 9.5_f32.min(rect.h * 0.2).min(rect.w * 0.2),
        DeviceForm::Monitor => 8.5_f32.min(rect.h * 0.2).min(rect.w * 0.2),
    };
    let bezel = if rect.w < 72. || rect.h < 64. {
        3.2
    } else {
        4.6
    };
    let glass = Rect::new(
        rect.x + bezel,
        rect.y + bezel,
        (rect.w - bezel * 2.).max(8.),
        (rect.h - bezel * 2.).max(8.),
    );
    let glass_r = (radius - bezel * 0.65).max(3.0);

    // 1. Soft multi-layer ambient drop shadow (expands smoothly when lifted during drag)
    let shadow_base = if screen.is_selected && !detached && !blocked {
        Color::hex(0x284EF5)
    } else if dark {
        Color::hex(0x000000)
    } else {
        Color::hex(0x10224A)
    };
    for i in (1..=5).rev() {
        let spread = i as f32 * (1.8 + screen.lift * 1.1);
        let alpha = (if screen.is_selected && !detached && !blocked {
            0.036
        } else if dark {
            0.055
        } else {
            0.025
        }) * (1.0 + screen.lift * 0.65);
        p.rounded(
            Rect::new(
                rect.x - spread * 0.55,
                rect.y + 4.5 + 5.0 * screen.lift - spread * 0.45,
                rect.w + spread * 1.1,
                rect.h + spread * 1.1,
            ),
            radius + spread * 0.55,
            shadow_base.alpha(alpha),
        );
    }

    // 2. Non-colliding ultra-thin aluminum lip on laptops (auto-fades if a screen touches below)
    if screen.form == DeviceForm::Laptop && !bottom_touching && rect.w >= 60. {
        let lip_over = (rect.w * 0.045).min(9.0);
        let lip = Rect::new(rect.x - lip_over, rect.y + rect.h - 0.5, rect.w + lip_over * 2., 3.8);
        p.fill_gradient(
            lip,
            [0.5, 0.5, 3.0, 3.0],
            GradientShape::Linear(90.),
            &[
                ColorStop::new(Color::hex(0x98A0AE), 0.0),
                ColorStop::new(Color::hex(0xEEF1F6), 0.14),
                ColorStop::new(Color::hex(0xC6CCD6), 0.50),
                ColorStop::new(Color::hex(0xEEF1F6), 0.86),
                ColorStop::new(Color::hex(0x8B919D), 1.0),
            ],
        );
    }

    // 3. Outer halo ring for Selected / Viewing / Detached / Overlap / File-Drop states
    if blocked || detached || screen.is_selected || screen.is_receiving || screen.is_viewing {
        let halo_rect = Rect::new(rect.x - 3.5, rect.y - 3.5, rect.w + 7.0, rect.h + 7.0);
        let halo_r = radius + 3.5;
        let mut ring = Path::new();
        add_rounded_rect(&mut ring, halo_rect, halo_r);
        let dashes = [6.0, 4.0];
        if blocked || detached {
            p.stroke_path(
                &ring,
                StrokeStyle::new(if blocked { 2.2 } else { 2.0 })
                    .cap(LineCap::Round)
                    .dash(&dashes, 0.0),
                amber,
            );
        } else if screen.is_receiving {
            p.stroke_path(
                &ring,
                StrokeStyle::new(2.2).cap(LineCap::Round).dash(&dashes, 0.0),
                blue,
            );
        } else if screen.is_selected {
            p.stroke_path(&ring, StrokeStyle::new(2.0), blue);
        } else {
            p.stroke_path(&ring, StrokeStyle::new(2.0), blue.alpha(0.76));
        }
    }

    // 4. Hardware bezel outer backing
    let bezel_alpha = if blocked { 0.80 } else { 1.0 };
    p.fill_gradient(
        rect,
        radius,
        GradientShape::Linear(145.),
        &[
            ColorStop::new(Color::hex(0x2E3242).alpha(bezel_alpha), 0.0),
            ColorStop::new(Color::hex(0x101218).alpha(bezel_alpha), 0.58),
            ColorStop::new(Color::hex(0x1F222C).alpha(bezel_alpha), 1.0),
        ],
    );

    // 5. Inner 2D panoramic screen glass (continuous cobalt caustics when reachable, desaturated slate when detached!)
    if screen.screen_off {
        p.fill_gradient(
            glass,
            glass_r,
            GradientShape::Linear(155.),
            &[
                ColorStop::new(Color::hex(0x5B6372).alpha(bezel_alpha), 0.0),
                ColorStop::new(Color::hex(0x3B414D).alpha(bezel_alpha), 0.55),
                ColorStop::new(Color::hex(0x2A2F39).alpha(bezel_alpha), 1.0),
            ],
        );
    } else if detached || blocked {
        p.fill_gradient(
            glass,
            glass_r,
            GradientShape::Linear(155.),
            &[
                ColorStop::new(Color::hex(0xBAC2CE).alpha(bezel_alpha), 0.0),
                ColorStop::new(Color::hex(0x8D97A8).alpha(bezel_alpha), 0.55),
                ColorStop::new(Color::hex(0x6D778A).alpha(bezel_alpha), 1.0),
            ],
        );
    } else {
        paint_panoramic_caustics(p, glass, glass_r, union);
    }

    // Cleanly re-stroke the inner bezel border so caustic ribbons stay razor-crisp inside rounded glass
    let mut inner_mask = Path::new();
    add_rounded_rect(
        &mut inner_mask,
        Rect::new(
            glass.x - bezel * 0.45,
            glass.y - bezel * 0.45,
            glass.w + bezel * 0.9,
            glass.h + bezel * 0.9,
        ),
        glass_r + bezel * 0.45,
    );
    p.stroke_path(
        &inner_mask,
        StrokeStyle::new(bezel * 0.95),
        Color::hex(0x14161E).alpha(bezel_alpha),
    );

    // Subtle metallic outer chamfer highlight
    let mut chamfer = Path::new();
    add_rounded_rect(
        &mut chamfer,
        Rect::new(rect.x + 0.5, rect.y + 0.5, rect.w - 1.0, rect.h - 1.0),
        radius - 0.5,
    );
    p.stroke_path(
        &chamfer,
        StrokeStyle::new(0.9),
        Color::hex(0x9AA6BC).alpha(0.38),
    );

    // 6. Subtle non-colliding hardware micro-hints (camera notch / phone island)
    if screen.form == DeviceForm::Laptop && glass.w >= 74. {
        let nw = (glass.w * 0.14).clamp(16., 32.);
        p.rounded(
            Rect::new(glass.x + (glass.w - nw) * 0.5, glass.y - 0.5, nw, 4.5),
            [0., 0., 3.5, 3.5],
            Color::hex(0x0D0F14),
        );
    } else if screen.form == DeviceForm::Phone && glass.w >= 26. && glass.h >= 54. {
        let iw = (glass.w * 0.34).clamp(10., 22.);
        p.rounded(
            Rect::new(glass.x + (glass.w - iw) * 0.5, glass.y + 4.0, iw, 3.5),
            2.0,
            Color::hex(0x0D0F14).alpha(0.76),
        );
    }

    // 7. File-drop receiving wash inside glass
    if screen.is_receiving {
        p.rounded(glass, glass_r, blue.alpha(0.24));
    }

    // 7b. Subtle standby dot in top-right corner for dormant WAN-reachable peers ("跨网待机 · 按需接通")
    if screen.is_dormant && !screen.is_local && glass.w >= 34.0 && glass.h >= 28.0 {
        let dx = glass.x + glass.w - 13.0;
        let dy = glass.y + 6.0;
        p.rounded(Rect::new(dx - 1.5, dy - 1.5, 10.0, 10.0), 5.0, Color::hex(0xFFFFFF).alpha(0.85));
        p.rounded(Rect::new(dx, dy, 7.0, 7.0), 3.5, Color::hex(0x60A5FA));
    }

    // 8. Embedded Screen HUD (shared budget prevents overlap and honors seam clearance)
    paint_screen_hud(p, screen, glass, detached || blocked, top_seam_btn, bottom_seam_btn);
}

fn paint_panoramic_caustics(p: &mut Painter<'_>, glass: Rect, radius: f32, union: Rect) {
    // 1. Continuous 2D sky-to-cobalt base evaluated in shared union coordinates, clipped to `glass`
    let mut glass_path = Path::new();
    add_rounded_rect(&mut glass_path, glass, radius);
    p.fill_path_gradient(
        &glass_path,
        FillRule::NonZero,
        GradientShape::Linear(168.),
        &[
            ColorStop::new(Color::hex(0x96CCFF), 0.0),
            ColorStop::new(Color::hex(0xBAE7FF), 0.22),
            ColorStop::new(Color::hex(0x4F8BFF), 0.48),
            ColorStop::new(Color::hex(0x233CE8), 0.76),
            ColorStop::new(Color::hex(0x0A1A78), 1.0),
        ],
        union,
    );

    // 2. Layered luminous caustic wave ribbons evaluated and shaded in shared 2D union coordinates
    let ribbons: [(f32, f32, f32, f32, f32, Color, Color); 4] = [
        (0.14, 0.13, 5.6, -0.35, 0.19, Color::hex(0xE8FDFF).alpha(0.72), Color::hex(0x254BFD).alpha(0.04)),
        (0.38, 0.16, 6.2, -1.05, 0.22, Color::hex(0xD2F6FF).alpha(0.66), Color::hex(0x1632F0).alpha(0.08)),
        (0.62, 0.15, 6.8, -1.45, 0.26, Color::hex(0xBCEBFF).alpha(0.58), Color::hex(0x0B1EB6).alpha(0.14)),
        (0.84, 0.12, 7.4, -2.15, 0.24, Color::hex(0x9BD9FF).alpha(0.45), Color::hex(0x061066).alpha(0.18)),
    ];

    let steps = 22usize;
    let gy0 = glass.y + 1.0;
    let gy1 = glass.y + glass.h - 1.0;
    let union_bottom = union.y + union.h;

    for (base_v, amp, freq, phase, slope, top_col, bot_col) in ribbons {
        let mut path = Path::new();
        let mut any_visible = false;
        for step in 0..=steps {
            let frac = step as f32 / steps as f32;
            let px = glass.x + frac * glass.w;
            let u = ((px - union.x) / union.w).clamp(0.0, 1.0);
            let wave_v = base_v + amp * (freq * u + phase).sin() - slope * u;
            let py = union.y + wave_v * union.h;
            if py < gy1 {
                any_visible = true;
            }
            let cy = py.clamp(gy0, gy1);
            if step == 0 {
                path.move_to(px, cy);
            } else {
                path.line_to(px, cy);
            }
        }
        if !any_visible {
            continue;
        }
        path.line_to(glass.x + glass.w, gy1)
            .line_to(glass.x, gy1)
            .close();
        // Evaluate ribbon gradient in shared union coordinates so vertical seams stay seamless.
        let ribbon_top_y = union.y + (base_v - amp - slope.max(0.0)).max(0.0) * union.h;
        let area = Rect::new(
            union.x,
            ribbon_top_y,
            union.w,
            (union_bottom - ribbon_top_y).max(1.0),
        );
        p.fill_path_gradient(
            &path,
            FillRule::NonZero,
            GradientShape::Linear(180.),
            &[
                ColorStop::new(top_col, 0.0),
                ColorStop::new(top_col.mix(bot_col, 0.45), 0.28),
                ColorStop::new(bot_col, 1.0),
            ],
            area,
        );
    }
}

#[derive(Debug, Clone, Copy)]
struct HudSlot {
    x_override: Option<f32>,
    y: f32,
    h: f32,
    compact: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreenBadgeKind {
    None,
    Slide,
    PhoneDrawer,
    Viewing,
}

fn screen_badge_kind(screen: &ScreenBox) -> ScreenBadgeKind {
    if screen.is_local || screen.panel_number > 1 {
        return ScreenBadgeKind::None;
    }
    if screen.is_viewing {
        ScreenBadgeKind::Viewing
    } else if screen.is_slide_screen && !screen.screen_off {
        if screen.form == DeviceForm::Phone {
            ScreenBadgeKind::PhoneDrawer
        } else {
            ScreenBadgeKind::Slide
        }
    } else {
        ScreenBadgeKind::None
    }
}

#[derive(Debug, Clone, Copy)]
struct ScreenHudLayout {
    focus: Option<HudSlot>,
    badge: Option<HudSlot>,
    plate: Option<HudSlot>,
    pointer_center: Option<Point>,
}

fn compute_focused_hud_layout(
    glass: Rect,
    top_y: f32,
    bot_y: f32,
    safe_h: f32,
    has_badge: bool,
) -> ScreenHudLayout {
    let compact_focus = glass.w < 96.0 || safe_h < 54.0;
    let compact_badge = glass.w < 78.0 || safe_h < 54.0;
    let compact_plate = glass.w < 92.0 || safe_h < 54.0;
    let focus_h = if compact_focus { 20.0 } else { 22.0 };
    let badge_h = if compact_badge { 18.0 } else { 20.0 };
    let plate_h = if compact_plate { 20.0 } else { 23.0 };
    let gap = 4.0;

    if safe_h >= focus_h + gap + plate_h {
        let focus = HudSlot {
            x_override: None,
            y: top_y,
            h: focus_h,
            compact: compact_focus,
        };
        let plate = HudSlot {
            x_override: None,
            y: bot_y - plate_h,
            h: plate_h,
            compact: compact_plate,
        };
        let badge = (has_badge && safe_h >= focus_h + gap + badge_h + gap + plate_h).then_some(
            HudSlot {
                x_override: None,
                y: focus.y + focus.h + gap,
                h: badge_h,
                compact: compact_badge,
            },
        );
        let upper_bottom = badge.map_or(focus.y + focus.h, |b| b.y + b.h);
        let mid_gap = plate.y - upper_bottom;
        let pointer_center = (glass.w >= 96.0 && mid_gap >= 26.0).then_some((
            glass.x + glass.w * 0.52,
            f32::midpoint(upper_bottom, plate.y),
        ));
        return ScreenHudLayout {
            focus: Some(focus),
            badge,
            plate: Some(plate),
            pointer_center,
        };
    }
    // Tight vertical budget: prioritize focus badge and omit secondary plate.
    if safe_h >= 16.0 && glass.w >= 20.0 {
        let h = safe_h.min(20.0);
        return ScreenHudLayout {
            focus: Some(HudSlot {
                x_override: None,
                y: top_y + (safe_h - h) * 0.5,
                h,
                compact: true,
            }),
            badge: None,
            plate: None,
            pointer_center: None,
        };
    }
    // When both top & bottom seam buttons pinch vertical space below 16px, shift the compact
    // focus badge into the clear left wing beside the 28px centered seam button if room allows.
    let side_w = (glass.w - 32.0) * 0.5;
    if side_w >= 16.0 && glass.h >= 20.0 {
        let h = 16.0_f32.min(glass.h - 4.0);
        return ScreenHudLayout {
            focus: Some(HudSlot {
                x_override: Some(glass.x + ((side_w - h) * 0.5).max(2.0)),
                y: glass.y + (glass.h - h) * 0.5,
                h,
                compact: true,
            }),
            badge: None,
            plate: None,
            pointer_center: None,
        };
    }
    ScreenHudLayout {
        focus: None,
        badge: None,
        plate: None,
        pointer_center: None,
    }
}

fn compute_screen_hud_layout(
    glass: Rect,
    is_focused: bool,
    badge_kind: ScreenBadgeKind,
    top_seam_btn: bool,
    bottom_seam_btn: bool,
) -> ScreenHudLayout {
    let top_y = glass.y + if top_seam_btn { 14.0 } else { 6.0 };
    let bot_y = glass.y + glass.h - if bottom_seam_btn { 14.0 } else { 6.0 };
    let safe_h = (bot_y - top_y).max(0.0);
    let has_badge = badge_kind != ScreenBadgeKind::None;

    if is_focused {
        return compute_focused_hud_layout(glass, top_y, bot_y, safe_h, has_badge);
    }

    let compact_badge = glass.w < 78.0 || safe_h < 54.0;
    let compact_plate = glass.w < 92.0 || safe_h < 54.0;
    let badge_h = if compact_badge { 18.0 } else { 20.0 };
    let plate_h = if compact_plate { 20.0 } else { 23.0 };
    let gap = 4.0;

    if safe_h >= plate_h {
        let badge = (has_badge && safe_h >= badge_h + gap + plate_h).then_some(HudSlot {
            x_override: None,
            y: top_y,
            h: badge_h,
            compact: compact_badge,
        });
        ScreenHudLayout {
            focus: None,
            badge,
            plate: Some(HudSlot {
                x_override: None,
                y: bot_y - plate_h,
                h: plate_h,
                compact: compact_plate,
            }),
            pointer_center: None,
        }
    } else if safe_h >= 16.0 && glass.w >= 20.0 {
        let h = safe_h.min(20.0);
        ScreenHudLayout {
            focus: None,
            badge: None,
            plate: Some(HudSlot {
                x_override: None,
                y: top_y + (safe_h - h) * 0.5,
                h,
                compact: true,
            }),
            pointer_center: None,
        }
    } else {
        ScreenHudLayout {
            focus: None,
            badge: None,
            plate: None,
            pointer_center: None,
        }
    }
}

fn paint_screen_hud(
    p: &mut Painter<'_>,
    screen: &ScreenBox,
    glass: Rect,
    warn: bool,
    top_touching: bool,
    bottom_touching: bool,
) {
    let badge_kind = screen_badge_kind(screen);
    let layout = compute_screen_hud_layout(
        glass,
        screen.is_focused && screen.panel_number <= 1,
        badge_kind,
        top_touching,
        bottom_touching,
    );
    if let Some(slot) = layout.focus {
        paint_embedded_focus(p, glass, slot);
    }
    if let Some(slot) = layout.badge {
        paint_embedded_badge(p, glass, slot, badge_kind);
    }
    if let Some((cx, cy)) = layout.pointer_center {
        paint_focus_pointer(p, cx, cy);
    }
    if let Some(slot) = layout.plate {
        paint_embedded_plate(p, screen, glass, slot, warn);
    }
}

fn paint_embedded_badge(
    p: &mut Painter<'_>,
    glass: Rect,
    slot: HudSlot,
    kind: ScreenBadgeKind,
) {
    let (label, icon, bg, border, fg) = match kind {
        ScreenBadgeKind::Viewing => (
            "画面中",
            IconName::Monitor,
            Color::hex(0x284EF5).alpha(0.96),
            Color::hex(0x9BB8FF).alpha(0.75),
            Color::hex(0xFFFFFF),
        ),
        ScreenBadgeKind::Slide => (
            "滑屏",
            IconName::Layers,
            Color::hex(0x13276E).alpha(0.80),
            Color::hex(0x8BB2FF).alpha(0.55),
            Color::hex(0xE9EEFF),
        ),
        ScreenBadgeKind::PhoneDrawer => (
            "小窗",
            IconName::Smartphone,
            Color::hex(0x13276E).alpha(0.84),
            Color::hex(0x8BB2FF).alpha(0.60),
            Color::hex(0xE9EEFF),
        ),
        ScreenBadgeKind::None => return,
    };

    if slot.compact {
        let w = (slot.h + 2.0).min(glass.w - 4.0).max(16.0);
        let px = glass.x + (glass.w - w) * 0.5;
        let pill = Rect::new(px, slot.y, w, slot.h);
        let r = (slot.h * 0.45).min(8.0);
        p.rounded(pill, r, border);
        p.rounded(
            Rect::new(pill.x + 1., pill.y + 1., pill.w - 2., pill.h - 2.),
            (r - 1.0).max(2.0),
            bg,
        );
        let icon_s = (slot.h - 6.0).clamp(10.0, 12.0);
        p.icon(
            icon,
            Rect::new(
                pill.x + (pill.w - icon_s) * 0.5,
                pill.y + (pill.h - icon_s) * 0.5,
                icon_s,
                icon_s,
            ),
            fg,
        );
    } else {
        let font = Font::ui(10.5).bold();
        let max_w = (glass.w - 8.0).max(24.0);
        let pw = (p.measure(font, label) + 27.0).min(max_w);
        let ph = slot.h;
        let px = glass.x + (glass.w - pw) * 0.5;
        let py = slot.y;
        let r = ph * 0.5;
        p.rounded(Rect::new(px, py, pw, ph), r, border);
        p.rounded(
            Rect::new(px + 1., py + 1., pw - 2., ph - 2.),
            (r - 1.0).max(2.0),
            bg,
        );
        p.icon(
            icon,
            Rect::new(px + 7.0, py + (ph - 12.0) * 0.5, 12.0, 12.0),
            fg,
        );
        p.text(font, (px + 22.0, py + 3.5), label, fg);
    }
}

fn paint_embedded_focus(p: &mut Painter<'_>, glass: Rect, slot: HudSlot) {
    let theme = *p.theme();
    let green = focus_ink(&theme);
    let bg = Color::hex(0xEBFBF3).alpha(0.95);
    let border = Color::hex(0x9CD9BF);

    if slot.compact {
        let w = if slot.x_override.is_some() {
            slot.h
        } else {
            (slot.h + 2.0).min(glass.w - 4.0).max(16.0)
        };
        let px = slot.x_override.unwrap_or(glass.x + (glass.w - w) * 0.5);
        let pill = Rect::new(px, slot.y, w, slot.h);
        let r = (slot.h * 0.35).min(7.0);
        p.rounded(pill, r, border);
        p.rounded(
            Rect::new(pill.x + 1., pill.y + 1., pill.w - 2., pill.h - 2.),
            (r - 1.0).max(2.0),
            bg,
        );
        let icon_s = (slot.h - 6.0).clamp(10.0, 14.0);
        p.icon(
            IconName::Keyboard,
            Rect::new(
                pill.x + (pill.w - icon_s) * 0.5,
                pill.y + (pill.h - icon_s) * 0.5,
                icon_s,
                icon_s,
            ),
            green,
        );
    } else {
        let font = Font::ui(11.0).bold();
        let label = "键鼠在此";
        let pw = p.measure(font, label) + 32.0;
        let ph = slot.h;
        let px = glass.x + (glass.w - pw) * 0.5;
        let py = slot.y;
        p.rounded(Rect::new(px, py, pw, ph), 11.0, border);
        p.rounded(Rect::new(px + 1., py + 1., pw - 2., ph - 2.), 10.0, bg);
        p.icon(
            IconName::Keyboard,
            Rect::new(px + 7.5, py + 4.0, 14., 14.),
            green,
        );
        p.text(font, (px + 25.0, py + 4.0), label, green);
    }
}

fn paint_focus_pointer(p: &mut Painter<'_>, cx: f32, cy: f32) {
    let mut cursor = Path::new();
    cursor
        .move_to(cx - 5.5, cy - 8.0)
        .line_to(cx - 5.5, cy + 7.0)
        .line_to(cx - 1.2, cy + 3.2)
        .line_to(cx + 2.5, cy + 8.5)
        .line_to(cx + 5.0, cy + 7.0)
        .line_to(cx + 1.4, cy + 1.8)
        .line_to(cx + 6.5, cy + 1.2)
        .close();
    let mut shadow = Path::new();
    shadow
        .move_to(cx - 4.5, cy - 6.5)
        .line_to(cx - 4.5, cy + 8.5)
        .line_to(cx - 0.2, cy + 4.7)
        .line_to(cx + 3.5, cy + 10.0)
        .line_to(cx + 6.0, cy + 8.5)
        .line_to(cx + 2.4, cy + 3.3)
        .line_to(cx + 7.5, cy + 2.7)
        .close();
    p.fill_path(&shadow, FillRule::NonZero, Color::hex(0x061648).alpha(0.36));
    p.fill_path(&cursor, FillRule::NonZero, Color::hex(0xFFFFFF));
}

fn paint_embedded_plate(
    p: &mut Painter<'_>,
    screen: &ScreenBox,
    glass: Rect,
    slot: HudSlot,
    warn: bool,
) {
    let plate_bg = if warn {
        Color::hex(0x7C4300).alpha(0.80)
    } else {
        Color::hex(0x0F1526).alpha(0.60)
    };
    let plate_border = if warn {
        Color::hex(0xFFD9A0).alpha(0.45)
    } else {
        Color::hex(0xFFFFFF).alpha(0.18)
    };

    let icon = if screen.screen_off {
        IconName::Moon
    } else {
        screen.icon
    };
    if slot.compact {
        let size = slot.h.min(glass.w - 4.0).max(16.0);
        let rect = Rect::new(glass.x + (glass.w - size) * 0.5, slot.y, size, slot.h);
        p.rounded(rect, 6.0, plate_border);
        p.rounded(
            Rect::new(rect.x + 1., rect.y + 1., rect.w - 2., rect.h - 2.),
            5.0,
            plate_bg,
        );
        let icon_s = (size - 7.0).clamp(10.0, 13.0);
        p.icon(
            icon,
            Rect::new(
                rect.x + (rect.w - icon_s) * 0.5,
                rect.y + (rect.h - icon_s) * 0.5,
                icon_s,
                icon_s,
            ),
            Color::hex(0xFFFFFF),
        );
        return;
    }

    let font = Font::ui(11.5).bold();
    let max_w = (glass.w - 16.0).max(48.0);
    let label = if screen.panel_number == 1 {
        format!("主屏 · {}", screen.id)
    } else if screen.panel_number > 1 {
        format!("屏幕 {} · {}", screen.panel_number, screen.id)
    } else if screen.is_local {
        format!("{} · 本机", screen.id)
    } else if screen.screen_off {
        format!("已息屏 · {}", screen.id)
    } else {
        screen.id.clone()
    };
    let text = truncate_to_width(p, font, &label, max_w - 28.0);
    let tw = p.measure(font, &text);
    let pw = (tw + 30.0).min(max_w);
    let ph = slot.h;
    let px = glass.x + (glass.w - pw) * 0.5;
    let py = slot.y;

    p.rounded(Rect::new(px, py, pw, ph), 8.0, plate_border);
    p.rounded(
        Rect::new(px + 1., py + 1., pw - 2., ph - 2.),
        7.0,
        plate_bg,
    );
    p.icon(
        icon,
        Rect::new(px + 7.5, py + 5.0, 13.0, 13.0),
        Color::hex(0xFFFFFF).alpha(0.92),
    );
    p.text(font, (px + 24.0, py + 4.5), text, Color::hex(0xFFFFFF));
}

fn paint_snap_guides(
    p: &mut Painter<'_>,
    moving: &ScreenBox,
    view: Transform,
    guides: &[SnapGuide],
) {
    let (w, h) = p.size();
    let blue = Color::hex(0x284EF5);
    let dashes = [4.0, 3.0];
    let style = StrokeStyle::new(1.0).cap(LineCap::Round).dash(&dashes, 0.0);
    let font = Font::ui(10.0).bold();

    for g in guides {
        match g.axis {
            GuideAxis::X => {
                let (gx, _) = view.point((g.coord_mm, 0.0));
                let y_min = moving.origin_mm.1.min(g.anchor_origin.1) - 16.0;
                let y_max = (moving.origin_mm.1 + moving.size_mm.1)
                    .max(g.anchor_origin.1 + g.anchor_size.1)
                    + 16.0;
                let (_, py1) = view.point((0.0, y_min));
                let (_, py2) = view.point((0.0, y_max));
                let py1 = py1.clamp(42.0, h - 54.0);
                let py2 = py2.clamp(42.0, h - 54.0);
                let mut line = Path::new();
                line.move_to(gx, py1).line_to(gx, py2);
                p.stroke_path(&line, style, blue.alpha(0.85));

                let bw = p.measure(font, g.label) + 12.0;
                let bx = (gx - bw * 0.5).clamp(8.0, (w - bw - 8.0).max(8.0));
                let by = (py1 - 20.0).clamp(44.0, (h - 72.0).max(44.0));
                p.rounded(Rect::new(bx, by, bw, 17.0), 5.0, blue);
                p.text(font, (bx + 6.0, by + 2.0), g.label, Color::hex(0xFFFFFF));
            }
            GuideAxis::Y => {
                let (_, gy) = view.point((0.0, g.coord_mm));
                let x_min = moving.origin_mm.0.min(g.anchor_origin.0) - 16.0;
                let x_max = (moving.origin_mm.0 + moving.size_mm.0)
                    .max(g.anchor_origin.0 + g.anchor_size.0)
                    + 16.0;
                let (px1, _) = view.point((x_min, 0.0));
                let (px2, _) = view.point((x_max, 0.0));
                let px1 = px1.clamp(8.0, w - 8.0);
                let px2 = px2.clamp(8.0, w - 8.0);
                let mut line = Path::new();
                line.move_to(px1, gy).line_to(px2, gy);
                p.stroke_path(&line, style, blue.alpha(0.85));

                let bw = p.measure(font, g.label) + 12.0;
                let bx = (px2 + 6.0).clamp(8.0, (w - bw - 8.0).max(8.0));
                let by = (gy - 8.5).clamp(44.0, (h - 72.0).max(44.0));
                p.rounded(Rect::new(bx, by, bw, 17.0), 5.0, blue);
                p.text(font, (bx + 6.0, by + 2.0), g.label, Color::hex(0xFFFFFF));
            }
        }
    }
}

type ScreenAnchor = ((f32, f32), (f32, f32));

fn snap_to_other_edges(
    x: f32,
    y: f32,
    peer_size: (f32, f32),
    anchors: &[ScreenAnchor],
) -> ((f32, f32), Vec<SnapGuide>) {
    let snap_thresh = 24.0;
    let (pw, ph) = peer_size;

    let mut best_dx = snap_thresh;
    let mut best_x = x;
    let mut x_guide: Option<SnapGuide> = None;

    let mut best_dy = snap_thresh;
    let mut best_y = y;
    let mut y_guide: Option<SnapGuide> = None;

    for &(anchor_origin, anchor_size) in anchors {
        let (ax, ay) = anchor_origin;
        let (aw, ah) = anchor_size;
        for (cand_x, label, line_x) in [
            (ax + aw, None, ax + aw),
            (ax - pw, None, ax),
            (ax, Some("左对齐"), ax),
            (ax + aw - pw, Some("右对齐"), ax + aw),
            (ax + (aw - pw) * 0.5, Some("居中"), ax + aw * 0.5),
        ] {
            let d = (x - cand_x).abs();
            if d < best_dx {
                best_dx = d;
                best_x = cand_x;
                x_guide = label.map(|lbl| SnapGuide {
                    axis: GuideAxis::X,
                    coord_mm: line_x,
                    label: lbl,
                    anchor_origin,
                    anchor_size,
                });
            }
        }
        for (cand_y, label, line_y) in [
            (ay + ah, None, ay + ah),
            (ay - ph, None, ay),
            (ay, Some("顶对齐"), ay),
            (ay + ah - ph, Some("底对齐"), ay + ah),
            (ay + (ah - ph) * 0.5, Some("居中"), ay + ah * 0.5),
        ] {
            let d = (y - cand_y).abs();
            if d < best_dy {
                best_dy = d;
                best_y = cand_y;
                y_guide = label.map(|lbl| SnapGuide {
                    axis: GuideAxis::Y,
                    coord_mm: line_y,
                    label: lbl,
                    anchor_origin,
                    anchor_size,
                });
            }
        }
    }

    let mut guides = Vec::with_capacity(2);
    if let Some(g) = x_guide {
        guides.push(g);
    }
    if let Some(g) = y_guide {
        guides.push(g);
    }
    // Rounding fractional display dimensions can turn a valid seam into an overlap.
    ((best_x, best_y), guides)
}

fn boxes_touch_mm(a: &ScreenBox, b: &ScreenBox) -> bool {
    a.touches_at(a.origin_mm, b, b.origin_mm)
}

fn compute_reachable_screens(boxes: &[ScreenBox]) -> Vec<bool> {
    let mut visited = vec![false; boxes.len()];
    if boxes.is_empty() {
        return visited;
    }
    visited[0] = true;
    let mut queue = vec![0usize];
    // Portal-slot-bound peers and bridged peers across an offline intermediate node are reachable
    // directly from local even when not physically adjacent in millimeters.
    for (idx, b) in boxes.iter().enumerate().skip(1) {
        if b.accepts_crossing && (b.portal_slot.is_some() || b.is_bridged) {
            visited[idx] = true;
            queue.push(idx);
        }
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlideChevronDir {
    Right,
    Left,
    Down,
    Up,
}

fn slide_seam_direction(ba: &ScreenBox, bb: &ScreenBox) -> Option<SlideChevronDir> {
    let (local, slide) = if ba.is_local && bb.is_slide_screen {
        (ba, bb)
    } else if bb.is_local && ba.is_slide_screen {
        (bb, ba)
    } else {
        return None;
    };
    let (lx0, ly0) = local.origin_mm;
    let (lx1, ly1) = (lx0 + local.size_mm.0, ly0 + local.size_mm.1);
    let (sx0, sy0) = slide.origin_mm;
    let (sx1, sy1) = (sx0 + slide.size_mm.0, sy0 + slide.size_mm.1);
    if (sx0 - lx1).abs() <= SEAM_EPSILON_MM {
        Some(SlideChevronDir::Right)
    } else if (sx1 - lx0).abs() <= SEAM_EPSILON_MM {
        Some(SlideChevronDir::Left)
    } else if (sy0 - ly1).abs() <= SEAM_EPSILON_MM {
        Some(SlideChevronDir::Down)
    } else if (sy1 - ly0).abs() <= SEAM_EPSILON_MM {
        Some(SlideChevronDir::Up)
    } else {
        None
    }
}

fn paint_slide_chevron(p: &mut Painter<'_>, (cx, cy): Point, dir: SlideChevronDir) {
    let mut chevron = Path::new();
    match dir {
        SlideChevronDir::Right => {
            chevron
                .move_to(cx - 2.2, cy - 4.0)
                .line_to(cx + 2.4, cy)
                .line_to(cx - 2.2, cy + 4.0);
        }
        SlideChevronDir::Left => {
            chevron
                .move_to(cx + 2.2, cy - 4.0)
                .line_to(cx - 2.4, cy)
                .line_to(cx + 2.2, cy + 4.0);
        }
        SlideChevronDir::Down => {
            chevron
                .move_to(cx - 4.0, cy - 2.2)
                .line_to(cx, cy + 2.4)
                .line_to(cx + 4.0, cy - 2.2);
        }
        SlideChevronDir::Up => {
            chevron
                .move_to(cx - 4.0, cy + 2.2)
                .line_to(cx, cy - 2.4)
                .line_to(cx + 4.0, cy + 2.2);
        }
    }
    p.stroke_path(
        &chevron,
        StrokeStyle::new(3.6).cap(LineCap::Round),
        Color::hex(0x1631B8).alpha(0.75),
    );
    p.stroke_path(
        &chevron,
        StrokeStyle::new(1.8).cap(LineCap::Round),
        Color::hex(0xFFFFFF).alpha(0.95),
    );
}

fn paint_seam_track(
    p: &mut Painter<'_>,
    from: Point,
    to: Point,
    slide_dir: Option<SlideChevronDir>,
    preview: bool,
    show_mid_btn: bool,
) {
    let glow = Color::hex(0x284EF5);
    let vertical = (from.0 - to.0).abs() < 1.0;
    if let Some(dir) = slide_dir {
        let (mx, my) = (from.0.midpoint(to.0), from.1.midpoint(to.1));
        let seam_len = (to.0 - from.0).hypot(to.1 - from.1);
        // Distinct dual-track cobalt slide seam communicating "push past edge to slide screen in".
        p.line(
            from,
            to,
            if preview { 17. } else { 12. },
            Color::hex(0x4E7CFF).alpha(if preview { 0.52 } else { 0.34 }),
        );
        if vertical {
            p.line((from.0 - 2.5, from.1), (to.0 - 2.5, to.1), 2.2, glow);
            p.line((from.0 + 2.5, from.1), (to.0 + 2.5, to.1), 2.2, glow);
        } else {
            p.line((from.0, from.1 - 2.5), (to.0, to.1 - 2.5), 2.2, glow);
            p.line((from.0, from.1 + 2.5), (to.0, to.1 + 2.5), 2.2, glow);
        }
        p.line(from, to, 1.5, Color::hex(0xDCE8FF).alpha(0.88));
        if show_mid_btn {
            if seam_len >= 76.0 {
                for frac in [0.20_f32, 0.80_f32] {
                    let pt = (
                        from.0 + (to.0 - from.0) * frac,
                        from.1 + (to.1 - from.1) * frac,
                    );
                    paint_slide_chevron(p, pt, dir);
                }
            }
        } else if seam_len >= 24.0 {
            paint_slide_chevron(p, (mx, my), dir);
        }
    } else {
        let halo = Color::hex(0x5B8CFF).alpha(if preview { 0.54 } else { 0.34 });
        p.line(from, to, if preview { 13. } else { 8. }, halo);
        p.line(from, to, 3.0, glow);
        // Subtle luminous center highlight inside the blue bridge
        let mid_a = (
            from.0 + (to.0 - from.0) * 0.25,
            from.1 + (to.1 - from.1) * 0.25,
        );
        let mid_b = (
            from.0 + (to.0 - from.0) * 0.75,
            from.1 + (to.1 - from.1) * 0.75,
        );
        p.line(mid_a, mid_b, 1.4, Color::hex(0xFFFFFF).alpha(0.62));
    }
}

fn draw_touching_seam(
    p: &mut Painter<'_>,
    ba: &ScreenBox,
    bb: &ScreenBox,
    a: Rect,
    b: Rect,
    preview: bool,
    dragging: bool,
) -> Option<SeamMidpoint> {
    let (canvas_w, canvas_h) = p.size();
    let slide_dir = slide_seam_direction(ba, bb);
    let mut result = None;

    let mut seam = |from: Point, to: Point| {
        let (mx, my) = (from.0.midpoint(to.0), from.1.midpoint(to.1));
        let vertical = (from.0 - to.0).abs() < 1.0;
        let show_mid_btn = !dragging
            && (from.0 - to.0).abs() + (from.1 - to.1).abs() > 42.0
            && seam_button_allowed(a, b, vertical)
            && mx >= 18.0
            && mx <= canvas_w - 18.0
            && my >= 48.0
            && my <= canvas_h - 52.0;

        paint_seam_track(p, from, to, slide_dir, preview, show_mid_btn);

        if show_mid_btn {
            // Subtle outer glow ring behind the real focusable CPUI seam switch button
            p.rounded(
                Rect::new(mx - 16.5, my - 16.5, 33.0, 33.0),
                16.5,
                Color::hex(0x4E7CFF).alpha(if slide_dir.is_some() { 0.30 } else { 0.20 }),
            );
            let target = if ba.is_focused { bb } else { ba };
            result = Some(SeamMidpoint {
                center: (mx, my),
                vertical,
                is_slide: slide_dir.is_some(),
                target_id: target.id.clone(),
                target_is_local: target.is_local,
                target_gen: target.generation,
                key_a: ba.id.clone(),
                key_b: bb.id.clone(),
                gen_a: ba.generation,
                gen_b: bb.generation,
                layout_sig: (
                    ba.origin_mm.0.round() as i32,
                    ba.origin_mm.1.round() as i32,
                    bb.origin_mm.0.round() as i32,
                    bb.origin_mm.1.round() as i32,
                ),
            });
        }
    };

    let (ax0, ay0) = ba.origin_mm;
    let (ax1, ay1) = (ax0 + ba.size_mm.0, ay0 + ba.size_mm.1);
    let (bx0, by0) = bb.origin_mm;
    let (bx1, by1) = (bx0 + bb.size_mm.0, by0 + bb.size_mm.1);

    if (bx0 - ax1).abs() <= SEAM_EPSILON_MM {
        let y0 = a.y.max(b.y) + 5.0;
        let y1 = (a.y + a.h).min(b.y + b.h) - 5.0;
        if y1 > y0 {
            let seam_x = a.x + a.w;
            seam((seam_x, y0), (seam_x, y1));
        }
    }
    if (bx1 - ax0).abs() <= SEAM_EPSILON_MM {
        let y0 = a.y.max(b.y) + 5.0;
        let y1 = (a.y + a.h).min(b.y + b.h) - 5.0;
        if y1 > y0 {
            let seam_x = a.x;
            seam((seam_x, y0), (seam_x, y1));
        }
    }
    if (by0 - ay1).abs() <= SEAM_EPSILON_MM {
        let x0 = a.x.max(b.x) + 5.0;
        let x1 = (a.x + a.w).min(b.x + b.w) - 5.0;
        if x1 > x0 {
            let seam_y = a.y + a.h;
            seam((x0, seam_y), (x1, seam_y));
        }
    }
    if (by1 - ay0).abs() <= SEAM_EPSILON_MM {
        let x0 = a.x.max(b.x) + 5.0;
        let x1 = (a.x + a.w).min(b.x + b.w) - 5.0;
        if x1 > x0 {
            let seam_y = a.y;
            seam((x0, seam_y), (x1, seam_y));
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_box(id: &str, origin: (f32, f32), size: (f32, f32), accepts_crossing: bool) -> ScreenBox {
        ScreenBox {
            panels: Vec::new(),
            panel_number: 0,
            id: id.to_owned(),
            generation: 0,
            lift: 0.,
            icon: IconName::Monitor,
            form: DeviceForm::Monitor,
            is_local: id == "local",
            is_focused: false,
            is_selected: false,
            is_receiving: false,
            is_slide_screen: false,
            is_viewing: false,
            is_dormant: false,
            portal_slot: None,
            seam_edge: None,
            is_bridged: false,
            path_tooltip: String::new(),
            accepts_crossing,
            screen_off: false,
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

    #[test]
    fn snap_reports_horizontal_center_and_bottom_alignment_guides() {
        let anchor = ((0.0, 0.0), (310.0, 195.0));
        // Stacked above local, nearly horizontally centered -> snaps to exact center with X guide
        let ((sx, sy), guides) = snap_to_other_edges(-140.0, -330.0, (597.0, 336.0), &[anchor]);
        assert!((sx - (-143.5)).abs() < 0.01);
        assert!((sy - (-336.0)).abs() < 0.01);
        assert!(guides.iter().any(|g| matches!(g.axis, GuideAxis::X) && g.label == "居中"));

        // Side-by-side bottom-aligned -> snaps to exact bottom edge with Y guide
        let ((rx, ry), r_guides) = snap_to_other_edges(316.0, -136.0, (597.0, 336.0), &[anchor]);
        assert!((rx - 310.0).abs() < 0.01);
        assert!((ry - (-141.0)).abs() < 0.01);
        assert!(r_guides.iter().any(|g| matches!(g.axis, GuideAxis::Y) && g.label == "底对齐"));
    }

    #[test]
    fn quick_placement_stays_reachable_when_wide_top_screen_overhangs_right_neighbor() {
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};

        let mk_device = |id: &str, w_mm: f32, h_mm: f32| {
            let mut spec = DisplaySpec::from_diagonal_inches(1920, 1080, 15.6, 1.0);
            spec.physical_width_mm = w_mm;
            spec.physical_height_mm = h_mm;
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                Platform::MacOs,
                DeviceRole::Control,
                spec,
                DeviceCapabilities::desktop_full(),
            )
        };
        let mk_peer = |id: &str, x: f32, y: f32, w: f32, h: f32| {
            let mut p = crate::state::test_hub_peer(mk_device(id, w, h), id, x, y, true);
            p.generation = 1;
            p
        };

        let mk_personal = |id: &str| unbezel_runtime::personal::PersonalDevice {
            name: id.into(),
            fingerprint: id.into(),
            platform: Platform::MacOs,
            paused: false,
        };
        let snap = AppSnapshot {
            local_device: Some(mk_device("local", 310.0, 195.0)),
            personal_joined: true,
            personal_devices: vec![
                mk_personal("wide_top"),
                mk_personal("right1"),
                mk_personal("target"),
            ],
            connected_peers: vec![
                mk_peer("wide_top", -200.0, -340.0, 800.0, 340.0),
                mk_peer("right1", 310.0, 0.0, 200.0, 195.0),
                mk_peer("target", -200.0, 0.0, 200.0, 195.0),
            ],
            ..Default::default()
        };
        assert_eq!(snap.screen_peers().count(), 3);
        let boxes = vec![
            mk_box("local", (0.0, 0.0), (310.0, 195.0), true),
            mk_box("wide_top", (-200.0, -340.0), (800.0, 340.0), true),
            mk_box("right1", (310.0, 0.0), (200.0, 195.0), true),
            mk_box("target", (-200.0, 0.0), (200.0, 195.0), true),
        ];

        // Global max_x is 600 (wide_top), which would leave a 90mm gap past right1 (x1=510).
        // Quick placement must chain to right1 at (510, 0) and remain physically reachable.
        let before = compute_reachable_screens(&boxes);
        let QuickPlacement::Ok(placed) =
            compute_quick_placement(&snap, &boxes, &before, 3, RelativeSide::Right, EdgeAlign::End)
        else {
            panic!("should find a reachable right-side placement");
        };
        assert!((placed.0 - 510.0).abs() < 0.01, "placed={placed:?}");
        assert!((placed.1 - 0.0).abs() < 0.01, "placed={placed:?}");
        assert!(reachable_with_override(&boxes, 3, Some(placed))[3]);
    }

    #[test]
    fn quick_placement_refuses_move_that_orphans_chained_display() {
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};

        let mk_device = |id: &str, w_mm: f32, h_mm: f32| {
            let mut spec = DisplaySpec::from_diagonal_inches(1920, 1080, 15.6, 1.0);
            spec.physical_width_mm = w_mm;
            spec.physical_height_mm = h_mm;
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                Platform::MacOs,
                DeviceRole::Control,
                spec,
                DeviceCapabilities::desktop_full(),
            )
        };
        let mk_peer = |id: &str, x: f32, y: f32, w: f32, h: f32| {
            let mut p = crate::state::test_hub_peer(mk_device(id, w, h), id, x, y, true);
            p.generation = 1;
            p
        };
        let mk_personal = |id: &str| unbezel_runtime::personal::PersonalDevice {
            name: id.into(),
            fingerprint: id.into(),
            platform: Platform::MacOs,
            paused: false,
        };

        // 3-screen chain Mac -> A -> B: quick-moving bridge screen A to Left must NOT silently disconnect B.
        let chain_snap = AppSnapshot {
            local_device: Some(mk_device("local", 310.0, 195.0)),
            personal_joined: true,
            personal_devices: vec![mk_personal("A"), mk_personal("B")],
            connected_peers: vec![
                mk_peer("A", 310.0, 0.0, 200.0, 195.0),
                mk_peer("B", 510.0, 0.0, 200.0, 195.0),
            ],
            ..Default::default()
        };
        let chain_boxes = vec![
            mk_box("local", (0.0, 0.0), (310.0, 195.0), true),
            mk_box("A", (310.0, 0.0), (200.0, 195.0), true),
            mk_box("B", (510.0, 0.0), (200.0, 195.0), true),
        ];
        let chain_reach = compute_reachable_screens(&chain_boxes);
        assert_eq!(
            compute_quick_placement(
                &chain_snap,
                &chain_boxes,
                &chain_reach,
                1,
                RelativeSide::Left,
                EdgeAlign::End,
            ),
            QuickPlacement::WouldDisconnect(vec!["B".into()])
        );
        // Moving leaf screen B to Left keeps all 3 displays connected.
        assert_eq!(
            compute_quick_placement(
                &chain_snap,
                &chain_boxes,
                &chain_reach,
                2,
                RelativeSide::Left,
                EdgeAlign::End,
            ),
            QuickPlacement::Ok((-200.0, 0.0))
        );
    }

    #[test]
    fn manual_offset_along_shared_edge_reports_no_active_alignment() {
        let local = mk_box("local", (0.0, 0.0), (310.0, 195.0), true);
        let offset = mk_box("offset", (310.0, -40.0), (310.0, 195.0), true);
        assert_eq!(
            relative_side_and_align(&offset, &local),
            (RelativeSide::Right, None, true)
        );

        let top = mk_box("top", (310.0, 0.0), (500.0, 336.0), true);
        assert_eq!(
            relative_side_and_align(&top, &local),
            (RelativeSide::Right, Some(EdgeAlign::Start), true)
        );

        let center = mk_box("center", (310.0, -70.5), (500.0, 336.0), true);
        assert_eq!(
            relative_side_and_align(&center, &local),
            (RelativeSide::Right, Some(EdgeAlign::Center), true)
        );

        let bottom = mk_box("bottom", (310.0, -141.0), (500.0, 336.0), true);
        assert_eq!(
            relative_side_and_align(&bottom, &local),
            (RelativeSide::Right, Some(EdgeAlign::End), true)
        );
    }

    #[test]
    fn compact_hud_layout_never_overlaps_and_honors_bottom_seam_clearance() {
        // 920x620 @ 70% zoom, vertically stacked identical displays (~48px glass height each)
        let compact = Rect::new(0.0, 0.0, 96.0, 48.0);
        let lower_focused =
            compute_screen_hud_layout(compact, true, ScreenBadgeKind::None, true, false);
        let focus = lower_focused.focus.expect("focus badge must stay visible");
        assert!(
            lower_focused.plate.is_none(),
            "tight height must hide secondary plate instead of colliding"
        );
        assert!(focus.y >= 14.0, "focus badge must clear top seam: {focus:?}");

        let upper_unfocused =
            compute_screen_hud_layout(compact, false, ScreenBadgeKind::None, false, true);
        let plate = upper_unfocused.plate.expect("plate should stay visible");
        assert!(
            plate.y + plate.h <= compact.h - 14.0 + 0.01,
            "plate must honor bottom seam clearance: {plate:?}"
        );

        // 920x620 @ 70% zoom, 3 vertically stacked identical 16:9 screens:
        // middle screen has outer height ~36.6px (<52px), so horizontal seam buttons are suppressed
        // and the centered focus badge sits cleanly inside glass with zero overlap.
        let stacked = vec![
            mk_box("local", (0.0, 0.0), (345.0, 194.0), true),
            mk_box("top", (0.0, -194.0), (345.0, 194.0), true),
            mk_box("bottom", (0.0, 194.0), (345.0, 194.0), true),
        ];
        for zoom in [70u16, 100u16] {
            let tf = Transform::fit(&stacked, (868.0, 272.8), zoom);
            let r_mid = tf.rect(&stacked[0]);
            let r_top = tf.rect(&stacked[1]);
            let r_bot = tf.rect(&stacked[2]);
            let has_top_btn = seam_button_allowed(r_top, r_mid, false);
            let has_bot_btn = seam_button_allowed(r_mid, r_bot, false);
            let bezel = if r_mid.w < 72. || r_mid.h < 64. {
                3.2
            } else {
                4.6
            };
            let glass = Rect::new(
                r_mid.x + bezel,
                r_mid.y + bezel,
                (r_mid.w - bezel * 2.).max(8.),
                (r_mid.h - bezel * 2.).max(8.),
            );
            let hud = compute_screen_hud_layout(
                glass,
                true,
                ScreenBadgeKind::None,
                has_top_btn,
                has_bot_btn,
            );
            let f = hud.focus.expect("focused middle screen keeps a focus cue");
            if has_top_btn {
                let top_btn_bottom = r_mid.y + 14.0;
                assert!(
                    f.y >= top_btn_bottom - 0.1 || f.x_override.is_some(),
                    "zoom={zoom}: focus overlaps top seam button: {f:?} vs {top_btn_bottom}"
                );
            }
            if has_bot_btn {
                let bot_btn_top = r_mid.y + r_mid.h - 14.0;
                assert!(
                    f.y + f.h <= bot_btn_top + 0.1 || f.x_override.is_some(),
                    "zoom={zoom}: focus overlaps bottom seam button: {f:?} vs {bot_btn_top}"
                );
            }
        }

        // Full-size focused display fits focus, center pointer, and plate without overlap
        let full = Rect::new(0.0, 0.0, 180.0, 120.0);
        let full_layout =
            compute_screen_hud_layout(full, true, ScreenBadgeKind::None, false, false);
        let f = full_layout.focus.unwrap();
        let pl = full_layout.plate.unwrap();
        let (_, ptr_y) = full_layout.pointer_center.unwrap();
        assert!(f.y + f.h + 4.0 <= pl.y);
        assert!(ptr_y > f.y + f.h + 8.0 && ptr_y < pl.y - 8.0);
    }

    #[test]
    fn slide_seam_direction_and_crossing_hint_distinguish_slide_peers() {
        let mut local = mk_box("local", (0.0, 0.0), (310.0, 195.0), true);
        local.is_focused = true;

        let physical_right = mk_box("studio", (310.0, 0.0), (310.0, 195.0), true);
        assert_eq!(slide_seam_direction(&local, &physical_right), None);
        assert_eq!(
            crossing_hint(&[local.clone(), physical_right]).1,
            "向右滑过蓝线即可跨屏"
        );

        for (origin, expected_dir, expected_hint) in [
            ((310.0, 0.0), SlideChevronDir::Right, "向右滑过双轨蓝线即可滑入画面"),
            ((-310.0, 0.0), SlideChevronDir::Left, "向左滑过双轨蓝线即可滑入画面"),
            ((0.0, 195.0), SlideChevronDir::Down, "向下滑过双轨蓝线即可滑入画面"),
            ((0.0, -195.0), SlideChevronDir::Up, "向上滑过双轨蓝线即可滑入画面"),
        ] {
            let mut slide_peer = mk_box("remote", origin, (310.0, 195.0), true);
            slide_peer.is_slide_screen = true;
            assert_eq!(slide_seam_direction(&local, &slide_peer), Some(expected_dir));
            assert_eq!(slide_seam_direction(&slide_peer, &local), Some(expected_dir));
            assert_eq!(crossing_hint(&[local.clone(), slide_peer]).1, expected_hint);
        }

        // Peer-to-peer seam does not render a local slide seam.
        let mut peer_a = mk_box("a", (310.0, 0.0), (310.0, 195.0), true);
        peer_a.is_slide_screen = true;
        let mut peer_b = mk_box("b", (620.0, 0.0), (310.0, 195.0), true);
        peer_b.is_slide_screen = true;
        assert_eq!(slide_seam_direction(&peer_a, &peer_b), None);
    }

    #[test]
    fn screen_badge_kind_and_hud_layout_avoid_overlap() {
        let local = mk_box("local", (0.0, 0.0), (310.0, 195.0), true);
        assert_eq!(screen_badge_kind(&local), ScreenBadgeKind::None);

        let mut peer = mk_box("studio", (310.0, 0.0), (310.0, 195.0), true);
        assert_eq!(screen_badge_kind(&peer), ScreenBadgeKind::None);

        peer.is_slide_screen = true;
        assert_eq!(screen_badge_kind(&peer), ScreenBadgeKind::Slide);

        let mut phone = mk_box("pixel", (310.0, 40.0), (72.0, 154.0), true);
        phone.form = DeviceForm::Phone;
        phone.is_slide_screen = true;
        assert_eq!(screen_badge_kind(&phone), ScreenBadgeKind::PhoneDrawer);
        phone.is_viewing = true;
        assert_eq!(screen_badge_kind(&phone), ScreenBadgeKind::Viewing);

        peer.screen_off = true;
        assert_eq!(screen_badge_kind(&peer), ScreenBadgeKind::None);

        peer.is_viewing = true;
        assert_eq!(screen_badge_kind(&peer), ScreenBadgeKind::Viewing);

        peer.panel_number = 2;
        assert_eq!(screen_badge_kind(&peer), ScreenBadgeKind::None);

        // Full focused glass stacks focus -> badge -> pointer -> plate with clean separation.
        let glass = Rect::new(0.0, 0.0, 200.0, 140.0);
        let focused = compute_screen_hud_layout(glass, true, ScreenBadgeKind::Viewing, false, false);
        let f = focused.focus.expect("focus slot");
        let b = focused.badge.expect("badge slot");
        let pl = focused.plate.expect("plate slot");
        assert!(f.y + f.h + 4.0 <= b.y + 0.01);
        assert!(b.y + b.h + 4.0 <= pl.y + 0.01);
        if let Some((_, py)) = focused.pointer_center {
            assert!(py > b.y + b.h && py < pl.y);
        }

        // Unfocused glass places badge cleanly at top honoring top seam clearance.
        let unfocused = compute_screen_hud_layout(
            Rect::new(0.0, 0.0, 140.0, 88.0),
            false,
            ScreenBadgeKind::Slide,
            true,
            false,
        );
        let b = unfocused.badge.expect("unfocused badge slot");
        let pl = unfocused.plate.expect("unfocused plate slot");
        assert!(b.y >= 14.0, "badge must clear top seam button: {b:?}");
        assert!(b.y + b.h + 4.0 <= pl.y + 0.01);
    }

    #[test]
    fn quick_dock_mode_toggle_and_tea_table_edge_conflict_hint() {
        use crate::config::DrawerMode;
        use crate::state::CircleInfo;
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};

        // Mode toggle emits SetPeerSlideMode only when switching to the opposite mode.
        assert!(quick_dock_mode_toggle_command("Studio", false, false).is_none());
        assert!(quick_dock_mode_toggle_command("Studio", true, true).is_none());
        assert!(matches!(
            quick_dock_mode_toggle_command("Studio", false, true),
            Some(UiCommand::SetPeerSlideMode { device_id, enabled: true }) if device_id == "Studio"
        ));
        assert!(matches!(
            quick_dock_mode_toggle_command("Studio", true, false),
            Some(UiCommand::SetPeerSlideMode { device_id, enabled: false }) if device_id == "Studio"
        ));

        let local_dev = DeviceInfo::new(
            DeviceId::new("Mac"),
            "Mac",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1920, 1080, 15.6, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let mut snap = AppSnapshot {
            local_device: Some(local_dev),
            circles: vec![CircleInfo {
                circle_id: "tea:home".into(),
                name: "我家".into(),
                ..Default::default()
            }],
            table_drawer_edge: "right".into(),
            table_drawer_mode: DrawerMode::Smart,
            ..Default::default()
        };

        let mut right_peer = mk_box("Studio", (310.0, 0.0), (310.0, 195.0), true);
        // Physical peer does not conflict with Tea Table drawer edge.
        assert!(!slide_tea_table_edge_conflict(&snap, &right_peer, true, RelativeSide::Right));

        // SlideScreen peer on the same edge as enabled Tea Table drawer triggers conflict hint.
        right_peer.is_slide_screen = true;
        assert!(slide_tea_table_edge_conflict(&snap, &right_peer, true, RelativeSide::Right));
        // Not directly touching local -> no conflict.
        assert!(!slide_tea_table_edge_conflict(&snap, &right_peer, false, RelativeSide::Right));
        // Different edge -> no conflict.
        assert!(!slide_tea_table_edge_conflict(&snap, &right_peer, true, RelativeSide::Left));

        // Drawer disabled or no circles -> no conflict.
        snap.table_drawer_mode = DrawerMode::Off;
        assert!(!slide_tea_table_edge_conflict(&snap, &right_peer, true, RelativeSide::Right));
        snap.table_drawer_mode = DrawerMode::Smart;
        snap.circles.clear();
        assert!(!slide_tea_table_edge_conflict(&snap, &right_peer, true, RelativeSide::Right));
    }

    #[test]
    fn paint_stage_renders_slide_seam_midpoint_with_is_slide_flag() {
        struct StageCanvasProbe {
            boxes: Vec<ScreenBox>,
            reach: Vec<bool>,
            midpoints: Vec<SeamMidpoint>,
        }
        impl cpui::App for StageCanvasProbe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let boxes = &self.boxes;
                let reach = &self.reach;
                let midpoints = &mut self.midpoints;
                ui.canvas(Sizing::FILL, 320.0).paint(|p| {
                    let view = Transform::fit(boxes, p.size(), 100);
                    let (m, _) = paint_stage(p, boxes, reach, view, None, false, &[], &[]);
        *midpoints = m;
                });
            }
        }

        let mut local = mk_box("local", (0.0, 0.0), (310.0, 195.0), true);
        local.is_focused = true;
        let mut slide_peer = mk_box("Studio", (310.0, 0.0), (310.0, 195.0), true);
        slide_peer.is_slide_screen = true;
        slide_peer.is_viewing = true;
        let boxes = vec![local, slide_peer];
        let reach = compute_reachable_screens(&boxes);

        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let mut surface = cpui::Offscreen::new(860.0, 320.0, 1.0).unwrap();
        let mut probe = StageCanvasProbe {
            boxes,
            reach,
            midpoints: Vec::new(),
        };
        ctx.frame(&mut surface, &mut probe);
        assert_eq!(probe.midpoints.len(), 1);
        assert!(probe.midpoints[0].is_slide);
        assert_eq!(probe.midpoints[0].target_id, "Studio");
    }

    #[test]
    fn portal_edge_slot_snapping_min_span_and_bridged_reachability_work() {
        use unbezel_proto::EdgePortalSlot;

        // Snapping honors 1/2 and 1/3 ticks cleanly.
        assert!((snap_portal_ratio(0.49) - 0.5).abs() < 0.001);
        assert!((snap_portal_ratio(0.34) - (1.0 / 3.0)).abs() < 0.001);
        assert!((snap_portal_ratio(0.66) - (2.0 / 3.0)).abs() < 0.001);
        assert!((snap_portal_ratio(0.01) - 0.0).abs() < 0.001);
        assert!((snap_portal_ratio(0.99) - 1.0).abs() < 0.001);

        // Minimum span 20% enforced when dragging start or end handle.
        let slot = EdgePortalSlot {
            edge: Edge::Right,
            start_ratio: 0.0,
            end_ratio: 0.5,
        };
        let dragged_start = apply_portal_handle_drag(slot, true, 0.48);
        assert!(
            dragged_start.end_ratio - dragged_start.start_ratio >= 0.199,
            "start drag violated min 20% span: {dragged_start:?}"
        );
        let dragged_end = apply_portal_handle_drag(slot, false, 0.05);
        assert!(
            dragged_end.end_ratio - dragged_end.start_ratio >= 0.199,
            "end drag violated min 20% span: {dragged_end:?}"
        );

        // Portal-slotted SlideScreen peers and bridge-collapsed peers are reachable on the 2D map.
        let local = mk_box("local", (0.0, 0.0), (310.0, 195.0), true);
        let mut top_half = mk_box("OfficeMac", (310.0, 0.0), (310.0, 97.5), true);
        top_half.is_slide_screen = true;
        top_half.portal_slot = Some(EdgePortalSlot {
            edge: Edge::Right,
            start_ratio: 0.0,
            end_ratio: 0.5,
        });
        let mut bridged = mk_box("StudioWin", (900.0, 0.0), (310.0, 195.0), true);
        bridged.is_bridged = true;
        bridged.seam_edge = Some(Edge::Right);

        let boxes = vec![local, top_half, bridged];
        let reach = compute_reachable_screens(&boxes);
        assert_eq!(reach, vec![true, true, true]);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn stage_portal_drag_splits_third_peer_evenly_and_clears_slot_when_dragged_to_free_edge() {
        use unbezel_runtime::CrossingMode;
        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, EdgePortalSlot,
        };

        let local_info = DeviceInfo::new(
            DeviceId::new("local"),
            "Local",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2880, 1800, 14.2, 2.0),
            DeviceCapabilities::desktop_full(),
        );
        let lw = local_info.display.physical_width_mm;
        let lh = local_info.display.physical_height_mm;

        let mk_peer = |id: &str, ox: f32, oy: f32, slot: Option<EdgePortalSlot>| {
            let mut p = crate::state::test_hub_peer(
                DeviceInfo::new(
                    DeviceId::new(id),
                    id,
                    Platform::Windows,
                    DeviceRole::Control,
                    DisplaySpec::from_diagonal_inches(1920, 1080, 14.0, 1.0),
                    DeviceCapabilities::desktop_full(),
                ),
                format!("fp-{id}"),
                ox,
                oy,
                true,
            );
            p.crossing_mode = CrossingMode::SlideScreen;
            p.portal_slot = slot;
            p
        };

        let slot_a = EdgePortalSlot {
            edge: Edge::Right,
            start_ratio: 0.0,
            end_ratio: 0.5,
        };
        let slot_b = EdgePortalSlot {
            edge: Edge::Right,
            start_ratio: 0.5,
            end_ratio: 1.0,
        };
        let peer_a = mk_peer("PeerA", lw, 0.0, Some(slot_a));
        let peer_b = mk_peer("PeerB", lw, 0.0, Some(slot_b));
        let peer_c = mk_peer("PeerC", -310.0, 0.0, None);
        let pw = peer_a.device.display.physical_width_mm;
        let ph = peer_a.device.display.physical_height_mm;

        let snap = AppSnapshot {
            local_device: Some(local_info),
            connected_peers: vec![peer_a, peer_b, peer_c],
            ..AppSnapshot::default()
        };

        let local_box = mk_box("local", (0.0, 0.0), (lw, lh), true);
        let (oa, sa) = portal_slot_visual_rect_mm((lw, lh), (pw, ph), slot_a);
        let mut box_a = mk_box("PeerA", oa, sa, true);
        box_a.is_slide_screen = true;
        box_a.portal_slot = Some(slot_a);
        let (ob, sb) = portal_slot_visual_rect_mm((lw, lh), (pw, ph), slot_b);
        let mut box_b = mk_box("PeerB", ob, sb, true);
        box_b.is_slide_screen = true;
        box_b.portal_slot = Some(slot_b);
        let mut box_c = mk_box("PeerC", (-pw, 0.0), (pw, ph), true);
        box_c.is_slide_screen = true;

        let boxes = vec![local_box.clone(), box_a.clone(), box_b.clone(), box_c];

        // 1. Dragging 3rd SlideScreen peer `PeerC` onto already-slotted Right edge triggers split_even(3)!
        let StageDragOutcome::Commit(split_cmds) =
            plan_stage_drag_drop(&snap, &boxes, "PeerC", 1, (lw, 0.0))
        else {
            panic!("dragging 3rd SlideScreen peer onto slotted edge must commit split_even(3)");
        };
        assert_eq!(split_cmds.len(), 3);
        let mut assigned_ids: Vec<String> = Vec::new();
        for cmd in &split_cmds {
            match cmd {
                UiCommand::SetPeerPortalSlot {
                    device_id,
                    slot: Some(slot),
                } => {
                    assert_eq!(slot.edge, Edge::Right);
                    assert!((slot.span() - (1.0 / 3.0)).abs() < 0.01);
                    assigned_ids.push(device_id.clone());
                }
                other => panic!("expected SetPeerPortalSlot(Some), got {other:?}"),
            }
        }
        assert!(assigned_ids.contains(&"PeerA".to_owned()));
        assert!(assigned_ids.contains(&"PeerB".to_owned()));
        assert!(assigned_ids.contains(&"PeerC".to_owned()));

        // 2. Dragging portal-slotted `PeerA` off Right edge to free Left edge clears its portal_slot
        //    so it never snaps back, rebalances remaining `PeerB`, and updates `PeerA`'s position.
        let mut moving_a_boxes = vec![local_box, box_a, box_b];
        moving_a_boxes[1].size_mm = (pw, ph);
        let snap_two = AppSnapshot {
            local_device: snap.local_device.clone(),
            connected_peers: snap.connected_peers[..2].to_vec(),
            ..AppSnapshot::default()
        };
        let StageDragOutcome::Commit(leave_cmds) =
            plan_stage_drag_drop(&snap_two, &moving_a_boxes, "PeerA", 7, (-pw, 0.0))
        else {
            panic!("dragging portal-slotted peer to free edge must commit");
        };
        assert!(leave_cmds.iter().any(|c| matches!(
            c,
            UiCommand::SetPeerPortalSlot { device_id, slot: None } if device_id == "PeerA"
        )));
        assert!(leave_cmds.iter().any(|c| matches!(
            c,
            UiCommand::SetPeerPortalSlot {
                device_id,
                slot: Some(s),
            } if device_id == "PeerB" && s.edge == Edge::Right && (s.span() - 1.0).abs() < 0.01
        )));
        assert!(leave_cmds.iter().any(|c| matches!(
            c,
            UiCommand::UpdateDevicePosition {
                device_id,
                generation: 7,
                origin_x_mm,
                ..
            } if device_id == "PeerA" && (*origin_x_mm - (-pw)).abs() < 0.01
        )));
    }
}
