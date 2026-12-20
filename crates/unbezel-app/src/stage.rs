//! Physical screen layout. Drawing, hit testing and snap previews share one transform.
use cpui::{
    Color, ColorStop, CursorIcon, FillRule, Font, GradientShape, IconName, Painter, Path, Rect,
    Sizing, Ui,
};
use unbezel_runtime::{SEAM_EPSILON_MM, screens_can_cross};

use crate::{
    UiCommand, UnbezelApp, brand_ink,
    desk::focus_ink,
    device_icon,
    state::AppSnapshot,
    truncate_to_width,
};

type Point = (f32, f32);

#[derive(Debug, Default)]
pub(super) struct StageDragState {
    active: Option<ScreenDrag>,
    transform: Transform,
    menu: Option<ScreenMenu>,
    was_pressed: bool,
    last_click: Option<String>,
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
    moved: bool,
}

impl StageDragState {
    pub(super) fn retain_connected(&mut self, snap: &AppSnapshot) {
        let gone = |id: &str| !snap.screen_peers().any(|p| p.device.id.as_str() == id);
        if self.active.as_ref().is_some_and(|d| snap.screen_generation(&d.id) != Some(d.generation)) {
            self.active = None;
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
    fn fit(boxes: &[ScreenBox], (w, h): Point) -> Self {
        let (lw, lh) = boxes[0].size_mm;
        let (mut x0, mut y0, mut x1, mut y1) = (0.0_f32, 0.0_f32, lw, lh);
        for b in boxes {
            x0 = x0.min(b.origin_mm.0);
            y0 = y0.min(b.origin_mm.1);
            x1 = x1.max(b.origin_mm.0 + b.size_mm.0);
            y1 = y1.max(b.origin_mm.1 + b.size_mm.1);
        }
        // Reserve space above the group for focus and below for the contextual actions.
        let sx = (w - 96.) / (x1 - x0).max(lw * 2.);
        let sy = (h - 96.) / (y1 - y0).max(lh * 1.4);
        let scale = sx.min(sy).clamp(0.001, 0.92);
        Self {
            scale,
            origin: (
                w * 0.5 - x0.midpoint(x1) * scale,
                h * 0.5 - y0.midpoint(y1) * scale,
            ),
        }
    }

    fn rect(self, b: &ScreenBox) -> Rect {
        Rect::new(
            self.origin.0 + b.origin_mm.0 * self.scale,
            self.origin.1 + b.origin_mm.1 * self.scale,
            (b.size_mm.0 * self.scale).max(24.),
            (b.size_mm.1 * self.scale).max(24.),
        )
    }
}

struct ScreenBox {
    id: String,
    icon: IconName,
    is_local: bool,
    is_focused: bool,
    is_selected: bool,
    accepts_crossing: bool,
    origin_mm: Point,
    size_mm: Point,
    lift: f32,
}

fn screens(ui: &mut Ui<'_>, app: &UnbezelApp) -> Vec<ScreenBox> {
    let snap = &app.snap;
    let selected = if ui.files_hovering() {
        None
    } else {
        app.selected_peer_id.as_deref()
    };
    let dragging = app.stage_drag.active.as_ref().filter(|d| d.moved);
    let mut boxes = Vec::with_capacity(1 + snap.connected_peers.len());
    let local = snap.local_device.as_ref();
    boxes.push(ScreenBox {
        id: snap.local_id().to_owned(),
        icon: local.map_or(IconName::Laptop, |d| device_icon(d.platform)),
        is_local: true,
        is_focused: snap.active_focus == snap.local_id(),
        is_selected: selected == Some(snap.local_id()),
        accepts_crossing: true,
        origin_mm: (0., 0.),
        size_mm: local
            .filter(|d| d.display.is_valid())
            .map_or((310., 195.), |d| {
                (d.display.physical_width_mm, d.display.physical_height_mm)
            }),
        lift: 0.,
    });
    for peer in snap.screen_peers() {
        let id = peer.device.id.as_str();
        let pos = dragging.filter(|d| d.id == id);
        let display = peer.device.display;
        boxes.push(ScreenBox {
            id: id.to_owned(),
            icon: device_icon(peer.device.platform),
            is_local: false,
            is_focused: snap.active_focus == id,
            is_selected: selected == Some(id) || app.delivery.highlights(id),
            accepts_crossing: !peer.layout_conflict || pos.is_some(),
            origin_mm: pos.map_or((peer.origin_x_mm, peer.origin_y_mm), |d| d.live_mm),
            size_mm: if display.is_valid() {
                (display.physical_width_mm, display.physical_height_mm)
            } else {
                (72., 54.)
            },
            lift: ui.animate(("screen lift", id), if pos.is_some() { 1. } else { 0. }),
        });
    }
    boxes
}

impl UnbezelApp {
    pub(super) fn render_spatial_stage(&mut self, ui: &mut Ui<'_>) {
        let boxes = screens(ui, self);
        let reachable = compute_reachable_screens(&boxes);
        let height = (ui.window_size().1 * 0.42).clamp(252., 430.);
        let mut view = self.stage_drag.transform;
        let active = self.stage_drag.active.as_ref();
        let fixed = active.is_some();
        let moving = active
            .filter(|d| d.moved)
            .and_then(|d| boxes.iter().position(|b| b.id == d.id));
        let blocked =
            moving.is_some_and(|i| overlaps(&self.snap, &boxes[i].id, boxes[i].origin_mm));
        ui.column().w_fill().h(height).children(|ui| {
            let response = ui
                .canvas(Sizing::FILL, height)
                .rounded(16)
                .track_pointer()
                .aria_label("屏幕排列，拖动调整位置，双击切换键鼠")
                .paint(|p| {
                    let size = p.size();
                    if size.0 <= 1. || size.1 <= 1. {
                        return;
                    }
                    if !fixed || view.scale <= 0. {
                        view = Transform::fit(&boxes, size);
                    }
                    paint_stage(p, &boxes, &reachable, view, moving, blocked);
                });
            self.stage_drag.transform = view;
            self.stage_footer(ui, &boxes, &reachable, moving, blocked);
            let rect = response.rect();
            for screen in boxes.iter().filter(|b| !b.is_local) {
                if let Some(recipient) = self.snap.file_recipient(&screen.id) {
                    let r = view.rect(screen);
                    self.delivery
                        .register(Rect::new(r.x + rect.x, r.y + rect.y, r.w, r.h), recipient);
                }
            }
            let pointer = ui.pointer().map(|(x, y)| (x - rect.x, y - rect.y));
            let hit =
                pointer.and_then(|(x, y)| boxes.iter().rev().find(|b| view.rect(b).contains(x, y)));
            if !ui.files_hovering() {
                let hovered = hit.filter(|_| response.hovered());
                self.stage_input(ui, &boxes, response, pointer, hit);
                self.stage_menu(ui, &boxes, hovered, pointer, view);
            }
        });
    }

    fn stage_menu(
        &mut self,
        ui: &mut Ui<'_>,
        boxes: &[ScreenBox],
        hit: Option<&ScreenBox>,
        pointer: Option<Point>,
        view: Transform,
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
        let id = b.id.as_str();
        let (x, y) = if r.w >= 100. && r.h >= 80. {
            (r.x + r.w - 34., r.y + 4.)
        } else {
            (r.x + r.w - 5., r.y - 26.)
        };
        let open = ui.key(("screen menu", id), |ui| {
            ui.row()
                .absolute()
                .left(x)
                .top(y)
                .rounded(8)
                .bg_surface()
                .children(|ui| self.render_device_menu(ui, id, self.snap.peer_relation(id)))
        });
        self.stage_drag.menu = Some(ScreenMenu {
            id: id.to_owned(),
            trigger: Rect::new(x - 2., y - 2., 34., 34.),
            open,
        });
    }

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
        if drag.active.is_some() {
            ui.set_cursor(CursorIcon::Grabbing);
        } else if response.hovered()
            && let Some(screen) = hit
        {
            ui.set_cursor(if screen.is_local {
                CursorIcon::Pointer
            } else {
                CursorIcon::Grab
            });
            ui.tooltip(&response, format!("{}  ·  双击切换键鼠", screen.id));
        }

        if started
            && drag.active.is_none()
            && let (Some(b), Some(start_px)) = (hit, pointer)
        {
            self.selected_peer_id = Some(b.id.clone());
            if !b.is_local && let Some(generation) = self.snap.screen_generation(&b.id) {
                drag.active = Some(ScreenDrag {
                    generation,
                    id: b.id.clone(),
                    start_px,
                    start_mm: b.origin_mm,
                    live_mm: b.origin_mm,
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
                    .map(|b| (b.origin_mm, b.size_mm))
                    .collect();
                let live_mm = snap_to_other_edges(
                    d.start_mm.0 + dx / drag.transform.scale,
                    d.start_mm.1 + dy / drag.transform.scale,
                    b.size_mm,
                    &anchors,
                );
                if !d.moved || live_mm != d.live_mm {
                    d.live_mm = live_mm;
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
            if response.released() && pointer.is_some()
                && self.snap.screen_generation(&d.id) == Some(d.generation)
                && !overlaps(&self.snap, &d.id, d.live_mm)
            {
                self.send(UiCommand::UpdateDevicePosition {
                    device_id: d.id,
                    generation: d.generation,
                    origin_x_mm: d.live_mm.0,
                    origin_y_mm: d.live_mm.1,
                });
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
                self.send(UiCommand::FocusDevice {
                    device_id: b.id.clone(),
                });
            }
            ui.request_repaint();
        }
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
        let warn = if theme.is_dark() {
            Color::hex(0xFFC96F)
        } else {
            Color::hex(0x995700)
        };
        let detached = boxes
            .iter()
            .enumerate()
            .filter(|(i, _)| !reachable[*i])
            .max_by_key(|(_, b)| (!b.accepts_crossing, b.is_selected));
        ui.row()
            .absolute()
            .inset_x(16)
            .bottom(8)
            .h(30)
            .gap(8)
            .items_center()
            .children(|ui| {
                if let Some(i) = moving {
                    let (hint, ink) = if blocked {
                        ("屏幕重叠，松开后将保持原位", warn)
                    } else if reachable[i] {
                        ("已吸附，松开即可跨屏", brand_ink(&theme))
                    } else {
                        ("靠近屏幕边缘自动吸附，松开保存位置", theme.foreground)
                    };
                    ui.text(hint).text_sm().text_color(ink);
                } else if let Some((i, b)) = detached {
                    let reason = if b.accepts_crossing { "未贴合" } else { "位置重叠" };
                    ui.text(format!("{} {reason}，鼠标暂时无法滑入", b.id))
                        .w_fill()
                        .text_sm()
                        .text_color(warn)
                        .truncate()
                        .tooltip(&b.id);
                    if let Some(place) = nearest_placement(&self.snap, boxes, reachable, i)
                        && let Some(generation) = self.snap.screen_generation(&b.id)
                    {
                        if ui
                            .button(place.label)
                            .outline()
                            .small()
                            .tooltip(format!("将「{}」{}", b.id, place.label))
                            .clicked()
                        {
                            self.send(UiCommand::UpdateDevicePosition {
                                device_id: b.id.clone(),
                                generation,
                                origin_x_mm: place.origin.0,
                                origin_y_mm: place.origin.1,
                            });
                        }
                    } else {
                        ui.text("拖至蓝线出现即可跨屏").text_sm().muted();
                    }
                } else {
                    let (icon, hint) = crossing_hint(boxes);
                    ui.icon(icon).size(16).text_color(brand_ink(&theme));
                    ui.text(hint).text_sm();
                    ui.spacer();
                    ui.text("拖动排列  ·  双击切换键鼠").text_sm().muted();
                }
            });
    }
}

fn crossing_hint(boxes: &[ScreenBox]) -> (IconName, &'static str) {
    if let [a, b] = boxes
        && (a.is_focused || b.is_focused)
    {
        let (from, to) = if a.is_focused { (a, b) } else { (b, a) };
        if (from.origin_mm.0 + from.size_mm.0 - to.origin_mm.0).abs() <= SEAM_EPSILON_MM {
            return (IconName::ArrowRight, "向右滑过蓝线即可跨屏");
        }
        if (to.origin_mm.0 + to.size_mm.0 - from.origin_mm.0).abs() <= SEAM_EPSILON_MM {
            return (IconName::ArrowLeft, "向左滑过蓝线即可跨屏");
        }
        if from.origin_mm.1 < to.origin_mm.1 {
            return (IconName::ArrowDown, "向下滑过蓝线即可跨屏");
        }
        return (IconName::ArrowUp, "向上滑过蓝线即可跨屏");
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
            if !overlaps(snap, &target.id, origin) {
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

fn paint_stage(
    p: &mut Painter<'_>,
    boxes: &[ScreenBox],
    reachable: &[bool],
    view: Transform,
    moving: Option<usize>,
    blocked: bool,
) {
    let (w, h) = p.size();
    let theme = *p.theme();
    p.opaque();
    p.rounded(Rect::new(0., 0., w, h), 16., theme.background);
    let dot = theme.muted_foreground.alpha(0.15);
    let mut gy = 18.;
    while gy < h - 8. {
        let mut gx = 18.;
        while gx < w - 8. {
            p.rect(Rect::new(gx, gy, 1.5, 1.5), dot);
            gx += 24.;
        }
        gy += 24.;
    }

    let rects: Vec<_> = boxes.iter().map(|b| view.rect(b)).collect();
    for i in (0..boxes.len())
        .filter(|i| Some(*i) != moving)
        .chain(moving)
    {
        paint_screen(
            p,
            &boxes[i],
            rects[i],
            !reachable[i] || (blocked && Some(i) == moving),
        );
    }
    for i in 0..boxes.len() {
        for j in i + 1..boxes.len() {
            let preview = moving == Some(i) || moving == Some(j);
            if reachable[i]
                && reachable[j]
                && !(preview && blocked)
                && boxes_touch_mm(&boxes[i], &boxes[j])
            {
                draw_touching_seam(p, &boxes[i], &boxes[j], rects[i], rects[j], preview);
            }
        }
    }
    if let Some(i) = boxes.iter().position(|b| b.is_focused) {
        paint_focus(p, &rects, i);
    }
}
fn paint_screen(p: &mut cpui::Painter<'_>, screen: &ScreenBox, rect: Rect, detached: bool) {
    let theme = *p.theme();
    let dark = theme.is_dark();
    let edge = Color::hex(match (dark, detached, screen.is_selected) {
        (true, true, _) => 0xF2B460,
        (false, true, _) => 0xDA8D2E,
        (true, false, true) => 0x6589FF,
        (false, false, true) => 0x486CF6,
        (true, false, false) => 0x576175,
        (false, false, false) => 0xB5C2D4,
    });
    let ink = brand_ink(&theme);
    let blue = Color::hex(0x284EF5);

    let shadow = if dark {
        Color::hex(0x000000)
    } else {
        Color::hex(0x162950)
    };
    let radius = 10.0_f32.min(rect.h * 0.2).min(rect.w * 0.2);
    for i in (1..=6).rev() {
        let spread = i as f32 * (1.4 + screen.lift * 0.8);
        p.rounded(
            Rect::new(
                rect.x - spread * 0.65,
                rect.y + 3.8 + 4. * screen.lift - spread * 0.65,
                rect.w + 1.3 * spread,
                rect.h + 1.3 * spread,
            ),
            radius + spread * 0.65,
            shadow.alpha((if dark { 0.045 } else { 0.020 }) * (1. + screen.lift * 0.7)),
        );
    }
    let stroke = if screen.is_selected { 1.8 } else { 1.1 };
    p.rounded(
        Rect::new(
            rect.x - stroke,
            rect.y - stroke,
            rect.w + stroke * 2.,
            rect.h + stroke * 2.,
        ),
        radius + stroke,
        edge,
    );
    let selected = screen.is_selected;
    let (c1, c2, c3) = match (dark, selected) {
        (true, true) => (0x213054, 0x253B72, 0x2F57B4),
        (false, true) => (0xF3F7FF, 0xE1EAFF, 0x96B1FF),
        (true, false) => (0x222C3B, 0x1B2432, 0x25344A),
        (false, false) => (0xFFFFFF, 0xFFFFFF, 0xEAF0FA),
    };
    p.fill_gradient(
        rect,
        radius,
        GradientShape::Linear(145.),
        &[
            ColorStop::new(Color::hex(c1), 0.),
            ColorStop::new(Color::hex(c2), 0.58),
            ColorStop::new(Color::hex(c3), 1.),
        ],
    );
    if selected && rect.h >= 65. && rect.w >= 64. {
        paint_waves(p, rect, if dark { ink } else { blue });
    }
    let (cx, cy) = (rect.x + rect.w / 2., rect.y + rect.h / 2.);
    let large = rect.w >= 104. && rect.h >= 84.;
    if large || rect.w < 58. {
        let size = if large { 28. } else { 18. };
        let y = cy - if large { 27. } else { size * 0.5 };
        p.icon(
            screen.icon,
            Rect::new(cx - size * 0.5, y, size, size),
            if selected { ink } else { theme.foreground },
        );
    }
    if rect.w >= 58. {
        let font = Font::ui(if large { 14. } else { 11. }).bold();
        let title = truncate_to_width(p, font, &screen.id, rect.w - if large { 34. } else { 12. });
        p.text(
            font,
            (
                cx - p.measure(font, &title) / 2.,
                cy + if large { 8. } else { -7. },
            ),
            title,
            theme.foreground,
        );
    }
}

fn paint_waves(p: &mut Painter<'_>, rect: Rect, color: Color) {
    for (offset, opacity) in [(0., 0.075), (0.065, 0.079), (0.13, 0.082)] {
        let mut wave = Path::new();
        wave.move_to(rect.x, rect.y + rect.h * (0.60 + offset))
            .cubic_to(
                rect.x + rect.w * 0.45,
                rect.y + rect.h * (1.09 + offset * 0.48),
                rect.x + rect.w * 0.68,
                rect.y + rect.h * (0.35 + offset),
                rect.x + rect.w,
                rect.y + rect.h * (0.31 + offset * 0.42),
            )
            .line_to(rect.x + rect.w, rect.y + rect.h * (0.37 + offset * 0.42))
            .cubic_to(
                rect.x + rect.w * 0.75,
                rect.y + rect.h * (0.45 + offset),
                rect.x + rect.w * 0.49,
                rect.y + rect.h * (1.16 + offset * 0.48),
                rect.x,
                rect.y + rect.h * (0.692 + offset),
            )
            .close();
        p.fill_path(&wave, FillRule::NonZero, color.alpha(opacity));
    }
}

fn paint_focus(p: &mut Painter<'_>, rects: &[Rect], index: usize) {
    let theme = *p.theme();
    let dark = theme.is_dark();
    let rect = rects[index];
    let green = focus_ink(&theme);
    let line = if dark {
        Color::hex(0x275348)
    } else {
        Color::hex(0xAADFC9)
    };
    let bg = if dark {
        Color::hex(0x122D29)
    } else {
        Color::hex(0xEBFBF3)
    };
    let font = Font::ui(12.).bold();
    let width = p.measure(font, "键鼠在此") + 39.;
    let x = rect.x + (rect.w - width) * 0.5;
    let y = rect.y - 35.;
    let clear = |x: f32, y: f32| {
        x >= 4.
            && x + width <= p.size().0 - 4.
            && y >= 4.
            && y + 25. <= p.size().1 - 40.
            && rects
                .iter()
                .all(|s| x + width < s.x || x > s.x + s.w || y + 25. < s.y || y > s.y + s.h)
    };
    let candidates = [
        (x, y),
        (x, rect.y + rect.h + 8.),
        (rect.x - width - 8., rect.y + (rect.h - 25.) * 0.5),
        (rect.x + rect.w + 8., rect.y + (rect.h - 25.) * 0.5),
    ];
    if let Some((x, y)) = candidates.into_iter().find(|&(x, y)| clear(x, y)) {
        p.rounded(Rect::new(x, y, width, 25.), 12.5, line);
        p.rounded(Rect::new(x + 1., y + 1., width - 2., 23.), 11.5, bg);
        p.icon(
            IconName::Keyboard,
            Rect::new(x + 9., y + 5., 15., 15.),
            green,
        );
        p.text(font, (x + 29., y + 4.9), "键鼠在此", green);
    } else {
        p.rounded(Rect::new(rect.x + 3., rect.y + 3., 22., 20.), 6., bg);
        p.icon(
            IconName::Keyboard,
            Rect::new(rect.x + 6., rect.y + 5., 16., 16.),
            green,
        );
    }
}
type ScreenAnchor = ((f32, f32), (f32, f32));

fn snap_to_other_edges(
    x: f32,
    y: f32,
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

    // Rounding fractional display dimensions can turn a valid seam into an overlap.
    (best_x, best_y)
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

fn draw_touching_seam(
    p: &mut cpui::Painter<'_>,
    ba: &ScreenBox,
    bb: &ScreenBox,
    a: Rect,
    b: Rect,
    preview: bool,
) {
    let glow = Color::hex(0x284EF5);
    let halo = Color::hex(0x628AFF).alpha(if preview { 0.48 } else { 0.30 });
    let mut seam = |from: (f32, f32), to: (f32, f32)| {
        p.line(from, to, if preview { 12. } else { 7. }, halo);
        p.line(from, to, 3.0, glow);
        let (mx, my) = (from.0.midpoint(to.0), from.1.midpoint(to.1));
        if (from.0 - to.0).abs() + (from.1 - to.1).abs() > 40.0 {
            p.rounded(
                Rect::new(mx - 13., my - 13., 26., 26.),
                13.,
                p.theme().surface,
            );
            p.rounded(Rect::new(mx - 11.5, my - 11.5, 23., 23.), 11.5, glow);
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
            lift: 0.,
            icon: IconName::Monitor,
            is_local: id == "local",
            is_focused: false,
            is_selected: false,
            accepts_crossing,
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
