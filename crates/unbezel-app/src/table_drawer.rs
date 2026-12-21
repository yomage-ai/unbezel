//! Spatial Shared Coffee Table (共享茶几) tabletop canvas and flicker-free floating edge drawer.
//!
//! Highlights:
//! - Full-bleed natural-aspect-ratio photo cards with minimal text chrome.
//! - macOS Finder-style fanned pile stacking when multiple files or images are dropped together
//!   (all files in a stack are downloaded together in a single click).
//! - Freeform drag-and-drop placement with optimistic position tracking (zero release teleport).
//! - Flicker-free expand/collapse animation: compact edge handle never stretches during OS window
//!   resize handoff, and unpinned drawers auto-collapse cleanly when the mouse leaves.

use crate::{brand_ink, truncate_to_width};
use std::collections::HashMap;
use std::time::{Duration, Instant};

use cpui::{
    Bitmap, Color, ColorStop, CursorIcon, FillRule, Font, GradientShape, IconName, Options,
    Painter, Path, Rect, Sizing, Style, Theme, Ui, Window,
};
use unbezel_proto::{DisplaySpec, Edge};
use unbezel_runtime::DrawerPlacement;

use crate::backend::UiCommand;
use crate::config::DrawerMode;
use crate::state::{AppSnapshot, SharedTableItemInfo, format_bytes};

const AUTO_COLLAPSE_AFTER_MOUSE_UP: Duration = Duration::from_millis(360);
const AUTO_COLLAPSE_AFTER_LEAVE: Duration = Duration::from_millis(380);
const EXPAND_ENTER_GRACE: Duration = Duration::from_millis(550);
const MIN_DROP_FEEDBACK: Duration = Duration::from_millis(2_200);
const NOTICE_TTL: Duration = Duration::from_secs(3);
const DROP_FEEDBACK_TTL: Duration = Duration::from_secs(4);
const LANDING_ANIM_MS: f32 = 300.0;
const EXPAND_ANIM_SECS: f32 = 0.22;
const COLLAPSE_ANIM_SECS: f32 = 0.19;
const PEEK_HOVER_DWELL: Duration = Duration::from_millis(300);
const OPEN_HOVER_DWELL: Duration = Duration::from_millis(720);
const TAKEN_BADGE_TTL: Duration = Duration::from_secs(6);

// Y is measured independently of the current scroll extent. A removal below
// the fold must not rescale every other card.
const POSITION_UNIT: f32 = 256.0;
const FILE_CARD_W: f32 = 148.0;
const FILE_CARD_H: f32 = 96.0;
const PHOTO_MAX_W: f32 = 176.0;
const PHOTO_MAX_H: f32 = 152.0;
const PHOTO_MIN_SIDE: f32 = 82.0;
const STACK_PAD: f32 = 14.0;
const BOARD_PAD_X: f32 = 22.0;
const BOARD_PAD_Y: f32 = 18.0;

pub(crate) fn drawer_window() -> Window {
    Window::named("unbezel_table_drawer")
}

/// The signed catalog determines availability for both the UI and the input hub.
pub(crate) fn automatic_edge(mode: DrawerMode, edge: &str, has_tables: bool) -> Option<Edge> {
    if has_tables && mode != DrawerMode::Off {
        parse_drawer_edge(edge)
    } else {
        None
    }
}

pub(crate) fn parse_drawer_edge(raw: &str) -> Option<Edge> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "disabled" => None,
        "right" => Some(Edge::Right),
        "left" => Some(Edge::Left),
        "bottom" => Some(Edge::Bottom),
        _ => Some(Edge::Top),
    }
}

pub(crate) const fn drawer_edge_to_str(edge: Option<Edge>) -> &'static str {
    match edge {
        None => "off",
        Some(Edge::Top) => "top",
        Some(Edge::Right) => "right",
        Some(Edge::Left) => "left",
        Some(Edge::Bottom) => "bottom",
    }
}

pub(crate) const fn drawer_edge_label(raw: &str) -> &'static str {
    match raw.as_bytes() {
        b"right" => "右侧边缘",
        b"left" => "左侧边缘",
        b"off" | b"none" => "关闭自动弹出",
        _ => "顶部居中",
    }
}

fn logical_screen_size(display: Option<DisplaySpec>) -> (f32, f32) {
    let Some(d) = display else {
        return (1440.0, 900.0);
    };
    #[cfg(target_os = "macos")]
    {
        (
            d.pixel_width.max(640) as f32,
            d.pixel_height.max(480) as f32,
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let scale = d.scale_factor.max(1.0);
        (
            (d.pixel_width.max(640) as f32 / scale).max(640.0),
            (d.pixel_height.max(480) as f32 / scale).max(480.0),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DrawerFrame {
    Idle,
    Peek,
    Drag,
    Notice,
    Always,
    Expanded,
}

/// Center the drop surface under the pointer, respecting the Dock, menu bar
/// and secondary monitors whose desktop coordinates may be negative.
fn floating_bounds(point: (f32, f32), area: Rect) -> Rect {
    let width = 500.0_f32.min((area.w - 16.0).max(1.0));
    let height = 332.0_f32.min((area.h - 16.0).max(1.0));
    let left = area.x + 8.0;
    let top = area.y + 8.0;
    Rect::new(
        (point.0 - width * 0.5).clamp(left, (area.x + area.w - width - 8.0).max(left)),
        (point.1 - height * 0.5).clamp(top, (area.y + area.h - height - 8.0).max(top)),
        width,
        height,
    )
}

#[derive(Debug, Clone, Copy)]
enum FloatingPlacement {
    Pending(DrawerPlacement),
    Placed,
}

/// A drop near the middle uses the normal top dock. At the outer ends
/// of the screen keep the pointer over the same panel without clipping it.
fn top_drop_bounds(area: Rect, fraction: f32) -> Rect {
    let (width, height) = horizontal_drawer_size(area.w, area.h);
    let left = (area.w * fraction - width * 0.5).clamp(0.0, (area.w - width).max(0.0));
    Rect::new(area.x + left, area.y, width, height)
}

fn horizontal_drawer_size(width: f32, height: f32) -> (f32, f32) {
    ((width - 32.0).clamp(1.0, 680.0), (height - 88.0).clamp(1.0, 408.0))
}

fn drawer_window_bounds(
    edge: Edge,
    display: Option<DisplaySpec>,
    frame: DrawerFrame,
) -> (f32, f32, f32, f32) {
    let screen = display.map(unbezel_platform::DrawerScreen::query);
    let (left, top) = screen.map_or((0.0, 0.0), |s| s.logical_origin);
    let (x, y, w, h) = docked_bounds(edge, screen.map(|s| s.display), frame);
    (left + x, top + y, w, h)
}

fn drawer_pointer(ui: &Ui<'_>) -> Option<(f32, f32)> {
    #[cfg(windows)]
    {
        let (index, x, y) = unbezel_platform::win::pointer_on_monitor()?;
        let monitor = ui.monitors().get(index)?;
        Some((monitor.bounds.x + x / monitor.scale, monitor.bounds.y + y / monitor.scale))
    }
    #[cfg(not(windows))]
    {
        let _ = ui;
        #[cfg(target_os = "macos")]
        return unbezel_platform::mac::global_pointer_position();
        #[cfg(not(target_os = "macos"))]
        None
    }
}

fn docked_bounds(
    edge: Edge,
    display: Option<DisplaySpec>,
    frame: DrawerFrame,
) -> (f32, f32, f32, f32) {
    let (sw, sh) = logical_screen_size(display);
    let top = if cfg!(target_os = "macos") { 28.0 } else { 0.0 };
    let bottom = if cfg!(windows) { 0.0 } else { 52.0 };
    if frame != DrawerFrame::Expanded {
        let side = matches!(edge, Edge::Right | Edge::Left);
        let (w, h) = match frame {
            DrawerFrame::Idle if side => (10.0, 58.0),
            DrawerFrame::Idle => (58.0, 10.0),
            DrawerFrame::Peek => (112.0, 34.0),
            DrawerFrame::Drag => (166.0, 40.0),
            DrawerFrame::Notice => (244.0, 38.0),
            DrawerFrame::Always if side => (44.0, 152.0),
            DrawerFrame::Always => (172.0, 38.0),
            DrawerFrame::Expanded => unreachable!(),
        };
        let x = (sw - w) * 0.5;
        let y = (sh - h) * 0.5;
        return match edge {
            Edge::Top => (x, top, w, h),
            Edge::Right => (sw - w, y, w, h),
            Edge::Left => (0.0, y, w, h),
            Edge::Bottom => (x, sh - h - bottom, w, h),
        };
    }

    match edge {
        Edge::Right => {
            let w = 452.0_f32.min(sw - 32.0);
            let h = 556.0_f32.min(sh - 80.0);
            ((sw - w - 8.0).max(8.0), ((sh - h) * 0.5).max(40.0), w, h)
        }
        Edge::Left => {
            let w = 452.0_f32.min(sw - 32.0);
            let h = 556.0_f32.min(sh - 80.0);
            (8.0, ((sh - h) * 0.5).max(40.0), w, h)
        }
        Edge::Bottom => {
            let (w, h) = horizontal_drawer_size(sw, sh);
            (((sw - w) * 0.5).max(8.0), (sh - h - bottom).max(40.0), w, h)
        }
        Edge::Top => {
            let (w, h) = horizontal_drawer_size(sw, sh);
            (((sw - w) * 0.5).max(8.0), top, w, h)
        }
    }
}

/// Computes the exact edge-anchored compact pill rect inside ANY window size `(w, h)`.
/// This guarantees pixel-identical rendering before, during, and after the OS window resize handoff.
fn compact_pill_rect(edge: Edge, win_w: f32, win_h: f32) -> Rect {
    match edge {
        Edge::Top => {
            let pw = 166.0_f32.min((win_w - 6.0).max(40.0));
            let ph = 32.0_f32.min((win_h - 6.0).max(20.0));
            Rect::new(((win_w - pw) * 0.5).max(3.0), 3.0, pw, ph)
        }
        Edge::Bottom => {
            let pw = 166.0_f32.min((win_w - 6.0).max(40.0));
            let ph = 32.0_f32.min((win_h - 6.0).max(20.0));
            Rect::new(
                ((win_w - pw) * 0.5).max(3.0),
                (win_h - ph - 3.0).max(3.0),
                pw,
                ph,
            )
        }
        Edge::Right => {
            let pw = 38.0_f32.min((win_w - 6.0).max(20.0));
            let ph = 146.0_f32.min((win_h - 6.0).max(40.0));
            Rect::new(
                (win_w - pw - 3.0).max(3.0),
                ((win_h - ph) * 0.5).max(3.0),
                pw,
                ph,
            )
        }
        Edge::Left => {
            let pw = 38.0_f32.min((win_w - 6.0).max(20.0));
            let ph = 146.0_f32.min((win_h - 6.0).max(40.0));
            Rect::new(3.0, ((win_h - ph) * 0.5).max(3.0), pw, ph)
        }
    }
}

pub(crate) fn drawer_window_options(
    edge: Edge,
    display: Option<DisplaySpec>,
    state: &mut TableDrawerState,
    mode: DrawerMode,
) -> Options {
    let frame = state.target_frame(mode);
    state.frame = frame;
    state.frame_since = Instant::now();
    let (x, y, w, h) = drawer_window_bounds(edge, display, frame);
    crate::desktop_window("Unbezel 共享茶几")
        .size(w, h)
        .position(x, y)
        .always_on_top(true)
        .decorations(false)
        .transparent(true)
        .click_through(frame == DrawerFrame::Idle && mode == DrawerMode::Smart)
        .resizable(false)
        .focused(false)
        .skip_taskbar(true)
}

#[derive(Debug)]
struct PendingPosition {
    pos: [f32; 2],
    revision: u64,
    created_at_ms: u64,
}

/// Interactive drag, optimistic placement & landing animation state for a spatial Coffee Table.
#[derive(Debug, Default)]
pub(crate) struct CoffeeTableBoardState {
    dragging_key: Option<String>,
    hovered_key: Option<String>,
    menu_key: Option<String>,
    synced_circle: String,
    grab_offset_px: (f32, f32),
    press_start_px: (f32, f32),
    live_norm_pos: (f32, f32),
    was_pressed: bool,
    moved: bool,
    /// Optimistic positions committed immediately on mouse-up so cards never jump back
    /// during the async backend round-trip.
    optimistic_positions: HashMap<String, PendingPosition>,
    first_seen: HashMap<String, Instant>,
    taken_at: HashMap<String, Instant>,
    last_canvas_rect: Rect,
    scroll_viewport: Option<Rect>,
}

impl CoffeeTableBoardState {
    /// Converts a window pointer coordinate into a normalized tabletop drop coordinate (width fraction and vertical offset).
    pub(crate) fn pointer_to_drop_norm(&self, pointer_abs: Option<(f32, f32)>) -> Option<[f32; 2]> {
        let (px, py) = pointer_abs?;
        let r = self.last_canvas_rect;
        if r.w <= FILE_CARD_W + BOARD_PAD_X * 2.0 || r.h <= FILE_CARD_H + BOARD_PAD_Y * 2.0 {
            return None;
        }
        let lx = px - r.x;
        let ly = py - r.y;
        if lx < 0.0 || ly < 0.0 || lx > r.w || ly > r.h {
            return None;
        }
        let usable_w = (r.w - FILE_CARD_W - BOARD_PAD_X * 2.0).max(1.0);
        let usable_h = (r.h - FILE_CARD_H - BOARD_PAD_Y * 2.0).max(1.0);
        let nx = ((lx - BOARD_PAD_X - FILE_CARD_W * 0.5) / usable_w).clamp(0.0, 1.0);
        let ny = (ly - BOARD_PAD_Y - FILE_CARD_H * 0.5).clamp(0.0, usable_h) / POSITION_UNIT;
        Some([nx, ny])
    }

    pub(crate) fn is_dragging(&self) -> bool {
        self.dragging_key.is_some()
    }

    fn stage_position(&mut self, item: &SharedTableItemInfo, pos: [f32; 2]) {
        self.optimistic_positions.insert(
            item_storage_key(item),
            PendingPosition {
                pos,
                revision: item.revision,
                created_at_ms: item.created_at_ms,
            },
        );
    }

    // An intervening move from another device can supersede our edit before we see its echo.
    pub(crate) fn sync_positions(&mut self, snap: &AppSnapshot) {
        self.optimistic_positions.retain(|key, pending| {
            snap.shared_table_items.iter().any(|it| {
                it.created_at_ms == pending.created_at_ms
                    && it.revision <= pending.revision
                    && item_storage_key(it) == *key
            }) && snap.table_item_positions.get(key).is_none_or(|saved| {
                (saved[0] - pending.pos[0]).abs() > 0.003
                    || (saved[1] - pending.pos[1]).abs() > 0.003
            })
        });
    }

    pub(crate) fn clear_optimistic_positions(&mut self) {
        self.optimistic_positions.clear();
    }
}

#[derive(Debug)]
pub(crate) struct TableDrawerState {
    pub(crate) edge: Edge,
    pub(crate) pinned: bool,
    pub(crate) circle_id: String,
    pub(crate) expanded: bool,
    pub(crate) anim_t: f32,
    frame: DrawerFrame,
    frame_since: Instant,
    floating: Option<FloatingPlacement>,
    pub(crate) os_drag_active: bool,
    drag_circle: Option<String>,
    pub(crate) last_frame_at: Instant,
    pub(crate) expanded_at: Instant,
    pub(crate) pointer_entered_expanded: bool,
    pub(crate) auto_collapse_at: Option<Instant>,
    pub(crate) peek_hover_since: Option<Instant>,
    edge_inside: bool,
    peek_visible: bool,
    peek_leave_at: Option<Instant>,
    notice: Option<(String, String, Instant)>,
    unread: std::collections::HashSet<String>,
    drop_hold_until: Option<Instant>,
    pub(crate) last_drop_feedback: Option<(String, Instant)>,
    pub(crate) board: CoffeeTableBoardState,
}

impl Default for TableDrawerState {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            edge: Edge::Top,
            pinned: false,
            circle_id: String::new(),
            expanded: false,
            anim_t: 0.0,
            frame: DrawerFrame::Idle,
            frame_since: now,
            floating: None,
            os_drag_active: false,
            drag_circle: None,
            last_frame_at: now,
            expanded_at: now,
            pointer_entered_expanded: false,
            auto_collapse_at: None,
            peek_hover_since: None,
            edge_inside: false,
            peek_visible: false,
            peek_leave_at: None,
            notice: None,
            unread: std::collections::HashSet::new(),
            drop_hold_until: None,
            last_drop_feedback: None,
            board: CoffeeTableBoardState::default(),
        }
    }
}

impl TableDrawerState {
    pub(crate) fn sync_from_snapshot(&mut self, snap: &AppSnapshot) {
        let valid = !self.circle_id.is_empty()
            && snap.circles.iter().any(|c| c.circle_id == self.circle_id);
        if !valid {
            self.circle_id = snap.circles.first().map_or_default(|c| c.circle_id.clone());
        }
        if let Some((_, at)) = &self.last_drop_feedback
            && at.elapsed() >= DROP_FEEDBACK_TTL
        {
            self.last_drop_feedback = None;
        }
        self.unread
            .retain(|id| snap.circles.iter().any(|c| &c.circle_id == id));
        self.board.sync_positions(snap);
    }

    // Keep the audience seen on drag-enter even if a snapshot removes that table.
    fn accepts_drop(&mut self, hovering: bool, dropped: bool) -> bool {
        if hovering && self.drag_circle.is_none() {
            self.drag_circle = Some(self.circle_id.clone());
        }
        let valid = !self.circle_id.is_empty()
            && self.drag_circle.as_ref().is_none_or(|id| id == &self.circle_id);
        if !hovering || dropped {
            self.drag_circle = None;
        }
        valid
    }

    // Windows can pass completely transparent pixels through to the window below.
    // Include the top padding in the drop target while a file is at y = 0.
    fn top_drop_background(&self) -> Option<Color> {
        (cfg!(windows) && self.edge == Edge::Top && self.os_drag_active && self.expanded)
            .then(|| Color::hex(0x000000).alpha(1.0 / 255.0))
    }

    fn target_frame(&self, mode: DrawerMode) -> DrawerFrame {
        if self.expanded || self.anim_t > 0.002 {
            DrawerFrame::Expanded
        } else if self.os_drag_active {
            DrawerFrame::Drag
        } else if self.notice.is_some() {
            DrawerFrame::Notice
        } else if mode == DrawerMode::Always {
            DrawerFrame::Always
        } else if self.peek_visible {
            DrawerFrame::Peek
        } else {
            DrawerFrame::Idle
        }
    }

    pub(crate) fn reset_window(&mut self) {
        self.board.synced_circle.clear();
        self.floating = None;
        self.expanded = false;
        self.pinned = false;
        self.anim_t = 0.0;
        self.os_drag_active = false;
        self.auto_collapse_at = None;
        self.edge_inside = false;
        self.drop_hold_until = None;
        self.notice = None;
        self.clear_hover();
    }

    fn clear_hover(&mut self) {
        self.peek_hover_since = None;
        self.peek_visible = false;
        self.peek_leave_at = None;
    }

    pub(crate) fn begin_expand_transient(&mut self, now: Instant) {
        self.clear_hover();
        // A stationary pointer above the drawer must not reopen it after it closes.
        self.edge_inside = false;
        self.notice = None;
        self.expanded = true;
        self.expanded_at = now;
        self.pointer_entered_expanded = false;
        self.auto_collapse_at = None;
        self.drop_hold_until = None;
    }

    pub(crate) fn approach(&mut self, inside: bool) {
        self.edge_inside = inside && !self.expanded;
        if inside && self.os_drag_active && !self.expanded {
            self.begin_expand_transient(Instant::now());
        }
    }

    fn summon(&mut self, placement: DrawerPlacement) {
        if !self.os_drag_active || self.pinned || self.board.is_dragging() {
            return;
        }
        self.begin_expand_transient(Instant::now());
        self.floating = Some(FloatingPlacement::Pending(placement));
        self.board.last_canvas_rect = Rect::default();
        self.anim_t = 0.0;
    }

    pub(crate) fn on_drag_signal(
        &mut self,
        active: bool,
        edge: Edge,
        placement: Option<DrawerPlacement>,
    ) -> bool {
        self.edge = edge;
        self.os_drag_active = active;
        self.clear_hover();
        self.edge_inside = false;
        if active {
            self.auto_collapse_at = None;
            self.drop_hold_until = None;
            self.notice = None;
            if let Some(placement) = placement {
                self.summon(placement);
            }
        } else if !self.pinned && self.expanded {
            let target = Instant::now() + AUTO_COLLAPSE_AFTER_MOUSE_UP;
            self.auto_collapse_at = Some(self.auto_collapse_at.map_or(target, |t| t.max(target)));
        }
        active
    }

    pub(crate) fn on_remote_peek(&mut self, circle_id: &str, summary: &str) {
        self.unread.insert(circle_id.to_owned());
        if !self.expanded && !self.os_drag_active {
            self.clear_hover();
            self.notice = Some((
                circle_id.to_owned(),
                summary.to_owned(),
                Instant::now() + NOTICE_TTL,
            ));
        }
    }

    pub(crate) fn mark_read(&mut self, circle_id: &str) {
        self.unread.remove(circle_id);
        if self
            .notice
            .as_ref()
            .is_some_and(|(id, _, _)| id == circle_id)
        {
            self.notice = None;
        }
    }

    pub(crate) fn open_expanded_pinned(&mut self, edge: Edge, circle_id: &str) {
        self.edge = edge;
        self.pinned = true;
        self.begin_expand_transient(Instant::now());
        if !circle_id.is_empty() {
            circle_id.clone_into(&mut self.circle_id);
        }
    }

    fn update_hover(&mut self, now: Instant, over: bool, mode: DrawerMode) -> Option<Duration> {
        if self.os_drag_active || self.expanded || self.anim_t > 0.002 || mode == DrawerMode::Off {
            self.clear_hover();
            return None;
        }
        if let Some((_, _, until)) = &self.notice {
            if *until > now {
                return Some(*until - now);
            }
            self.notice = None;
        }
        if !over {
            self.peek_hover_since = None;
            if self.peek_visible {
                let until = *self
                    .peek_leave_at
                    .get_or_insert(now + AUTO_COLLAPSE_AFTER_LEAVE);
                if until > now {
                    return Some(until - now);
                }
                self.clear_hover();
            }
            return None;
        }
        self.peek_leave_at = None;
        let elapsed = now.saturating_duration_since(*self.peek_hover_since.get_or_insert(now));
        if elapsed >= OPEN_HOVER_DWELL {
            self.begin_expand_transient(now);
            return Some(Duration::ZERO);
        }
        if elapsed < PEEK_HOVER_DWELL && mode != DrawerMode::Always {
            return Some(PEEK_HOVER_DWELL.saturating_sub(elapsed));
        }
        self.peek_visible = true;
        Some(OPEN_HOVER_DWELL.saturating_sub(elapsed))
    }

    /// Evaluates mouse-leave auto-collapse for unpinned expanded drawers.
    /// Returns `Some(delay)` if a timer repaint should be scheduled.
    pub(crate) fn evaluate_auto_collapse(
        &mut self,
        now: Instant,
        pointer_inside: bool,
        hovering_drop: bool,
    ) -> Option<Duration> {
        if !self.expanded || self.pinned {
            self.auto_collapse_at = None;
            return None;
        }
        // Always evaluate the live input before a timer, including the frame
        // on which an earlier leave or mouse-up deadline expires.
        if self.os_drag_active || pointer_inside || hovering_drop || self.board.is_dragging() {
            if pointer_inside {
                self.pointer_entered_expanded = true;
            }
            self.auto_collapse_at = None;
            return None;
        }
        if self.auto_collapse_at.is_none() && !self.pointer_entered_expanded {
            let grace =
                EXPAND_ENTER_GRACE.saturating_sub(now.saturating_duration_since(self.expanded_at));
            if !grace.is_zero() {
                return Some(grace);
            }
        }

        let leave_at = *self
            .auto_collapse_at
            .get_or_insert(now + AUTO_COLLAPSE_AFTER_LEAVE);
        // Feedback is a minimum display time, never a reason to dismiss a busy window.
        let deadline = self
            .drop_hold_until
            .map_or(leave_at, |hold| hold.max(leave_at));
        if now < deadline {
            return Some(deadline.saturating_duration_since(now));
        }
        self.auto_collapse_at = None;
        self.drop_hold_until = None;
        self.expanded = false;
        self.pointer_entered_expanded = false;
        Some(Duration::ZERO)
    }

    /// Smoothly steps `anim_t` toward `1.0` (expanded) or `0.0` (collapsed handle).
    /// Returns `true` if another animation frame should be scheduled.
    pub(crate) fn advance_animation(&mut self, now: Instant) -> bool {
        let dt = now
            .saturating_duration_since(self.last_frame_at)
            .as_secs_f32()
            .clamp(0.0, 0.05);
        self.last_frame_at = now;
        let target = if self.expanded { 1.0 } else { 0.0 };
        if (self.anim_t - target).abs() <= 0.002 {
            self.anim_t = target;
            return false;
        }
        if target > self.anim_t {
            self.anim_t = (self.anim_t + dt / EXPAND_ANIM_SECS).min(1.0);
        } else {
            self.anim_t = (self.anim_t - dt / COLLAPSE_ANIM_SECS).max(0.0);
        }
        (self.anim_t - target).abs() > 0.002
    }
}

fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

fn ease_out_back(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let c1 = 1.25;
    let c3 = c1 + 1.0;
    1.0 + c3 * (t - 1.0).powi(3) + c1 * (t - 1.0).powi(2)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TileVisualKind {
    Image,
    Video,
    Audio,
    Pdf,
    Document,
    Archive,
    Code,
    Folder,
    Note,
    Link,
    Generic,
}

fn classify_item_visual(item: &SharedTableItemInfo) -> (TileVisualKind, String) {
    if item.is_text {
        if item.preview.trim().starts_with("https://") || item.preview.trim().starts_with("http://")
        {
            return (TileVisualKind::Link, "链接".to_owned());
        }
        return (TileVisualKind::Note, "便签".to_owned());
    }
    if item.files.len() > 1 {
        return (TileVisualKind::Folder, format!("{} 项", item.files.len()));
    }
    let name = item
        .files
        .first()
        .map_or(item.preview.as_str(), String::as_str);
    if name.contains('/') || name.contains('\\') {
        return (TileVisualKind::Folder, "文件夹".to_owned());
    }
    let ext = name
        .rsplit_once('.')
        .map_or_default(|(_, e)| e.trim().to_ascii_lowercase());
    let badge = if ext.is_empty() {
        "FILE".to_owned()
    } else {
        ext.chars().take(4).collect::<String>().to_ascii_uppercase()
    };
    let kind = match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "heic" | "heif" | "bmp" | "svg" | "avif"
        | "ico" | "tif" | "tiff" => TileVisualKind::Image,
        "mp4" | "mov" | "mkv" | "webm" | "avi" | "m4v" => TileVisualKind::Video,
        "mp3" | "wav" | "flac" | "m4a" | "aac" | "ogg" => TileVisualKind::Audio,
        "pdf" => TileVisualKind::Pdf,
        "doc" | "docx" | "md" | "txt" | "rtf" | "pages" | "ppt" | "pptx" | "xls" | "xlsx"
        | "csv" => TileVisualKind::Document,
        "zip" | "tar" | "gz" | "tgz" | "7z" | "rar" | "dmg" | "pkg" | "xz" => {
            TileVisualKind::Archive
        }
        "rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "go" | "swift" | "kt" | "java" | "c"
        | "cpp" | "h" | "json" | "toml" | "yaml" | "yml" | "html" | "css" | "sh" | "sql" => {
            TileVisualKind::Code
        }
        _ => TileVisualKind::Generic,
    };
    (kind, badge)
}

fn type_icon(kind: TileVisualKind) -> IconName {
    match kind {
        TileVisualKind::Image => IconName::Image,
        TileVisualKind::Video => IconName::Video,
        TileVisualKind::Audio => IconName::Music,
        TileVisualKind::Pdf | TileVisualKind::Document => IconName::FileText,
        TileVisualKind::Archive => IconName::Package,
        TileVisualKind::Code => IconName::Code,
        TileVisualKind::Folder => IconName::Folder,
        TileVisualKind::Note => IconName::MessageSquare,
        TileVisualKind::Link => IconName::Link,
        TileVisualKind::Generic => IconName::File,
    }
}

fn item_display_title(item: &SharedTableItemInfo) -> String {
    if item.is_text {
        return item.preview.trim().to_owned();
    }
    if item.files.len() == 1
        && let Some(first) = item.files.first()
    {
        return first
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(first.as_str())
            .to_owned();
    }
    if item.files.len() > 1 {
        if let Some(first) = item.files.first()
            && let Some((folder, _)) = first.split_once('/')
            && !folder.is_empty()
        {
            return format!("{folder}（{} 项）", item.files.len());
        }
        return format!("{} 个文件", item.files.len());
    }
    item.preview.clone()
}

fn item_storage_key(item: &SharedTableItemInfo) -> String {
    format!("{}:{}", item.source, item.id)
}

/// Computes the visual `(width, height)` for a tile.
/// Images with a decoded bitmap keep their true natural aspect ratio and fill the card edge-to-edge!
fn tile_visual_size(hero_thumb: Option<&Bitmap>) -> (f32, f32) {
    let Some(bmp) = hero_thumb else {
        return (FILE_CARD_W, FILE_CARD_H);
    };
    let (bw, bh) = bmp.size();
    if bw == 0 || bh == 0 {
        return (FILE_CARD_W, FILE_CARD_H);
    }
    let ratio = (bw as f32 / bh as f32).clamp(0.48, 2.15);
    let (mut w, mut h) = if ratio >= 1.0 {
        // Landscape / square photo: fill horizontal budget
        let w = PHOTO_MAX_W;
        let h = w / ratio;
        if h > PHOTO_MAX_H {
            (PHOTO_MAX_H * ratio, PHOTO_MAX_H)
        } else {
            (w, h)
        }
    } else {
        // Portrait photo: preserve tall aspect ratio like the reference screenshot
        let h = PHOTO_MAX_H;
        let w = h * ratio;
        if w > PHOTO_MAX_W {
            (PHOTO_MAX_W, PHOTO_MAX_W / ratio)
        } else {
            (w, h)
        }
    };
    if w < PHOTO_MIN_SIDE {
        w = PHOTO_MIN_SIDE;
    }
    if h < PHOTO_MIN_SIDE {
        h = PHOTO_MIN_SIDE;
    }
    (w.round(), h.round())
}

// The scroll extent and the default positions must use exactly the same column count.
// Saved positions and live dragging still use normalized coordinates on this canvas.
fn tile_grid(width: f32, sizes: &[(f32, f32)]) -> (Vec<Rect>, f32) {
    const GAP: f32 = 22.0;
    let usable = (width - 2.0 * BOARD_PAD_X).max(1.0);
    let max_width = sizes.iter().map(|size| size.0).fold(FILE_CARD_W, f32::max);
    let columns = (((usable + GAP) / (max_width + GAP)).floor() as usize).max(1);
    let pitch = ((usable + GAP) / columns as f32).min(max_width + 42.0);
    let mut y = BOARD_PAD_Y;
    let mut rects = Vec::with_capacity(sizes.len());
    for row in sizes.chunks(columns) {
        let height = row.iter().map(|size| size.1).fold(0.0, f32::max);
        for (col, &(w, h)) in row.iter().enumerate() {
            let x = BOARD_PAD_X + col as f32 * pitch + (max_width - w) / 2.0;
            rects.push(Rect::new(x.round(), (y + (height - h) / 2.0).round(), w, h));
        }
        y += height + GAP;
    }
    (rects, (y - GAP).max(BOARD_PAD_Y) + BOARD_PAD_Y)
}

fn stable_grid(
    width: f32,
    items: &[&SharedTableItemInfo],
    sizes: &[(f32, f32)],
    snap: &AppSnapshot,
    board: &CoffeeTableBoardState,
) -> (Vec<Rect>, f32) {
    if items.iter().all(|item| item.slot.is_none()) {
        return tile_grid(width, sizes);
    }
    // Slots use the same three columns on all devices, including narrow side drawers.
    // Reserve the maximum row height even before a preview arrives.
    let cell_width = ((width - 2.0 * BOARD_PAD_X - 24.0) / 3.0).clamp(1.0, PHOTO_MAX_W);
    let pitch = ((width - 2.0 * BOARD_PAD_X - cell_width) * 0.5).max(0.0);
    let mut bottom = 0.0_f32;
    let mut grid = Vec::with_capacity(items.len());
    for (item, &(w, h)) in items.iter().zip(sizes) {
        let slot = item.slot.unwrap_or_default().min(4095);
        let col = (slot % 3) as f32;
        let row = (slot / 3) as f32;
        let h = if w > cell_width && (w, h) != (FILE_CARD_W, FILE_CARD_H) {
            h * cell_width / w
        } else {
            h
        };
        let w = w.min(cell_width);
        let rect = Rect::new(
            BOARD_PAD_X + col * pitch + (cell_width - w) * 0.5,
            BOARD_PAD_Y + row * (PHOTO_MAX_H + 22.0),
            w,
            h,
        );
        let key = item_storage_key(item);
        let y = board
            .optimistic_positions
            .get(&key)
            .map(|p| &p.pos)
            .or_else(|| snap.table_item_positions.get(&key))
            .map_or(rect.y, |pos| BOARD_PAD_Y + pos[1] * POSITION_UNIT);
        bottom = bottom.max(y + h + BOARD_PAD_Y);
        grid.push(rect);
    }
    (grid, bottom.ceil())
}

fn norm_to_card_rect(
    nx: f32,
    ny: f32,
    card_w: f32,
    card_h: f32,
    canvas_w: f32,
    canvas_h: f32,
) -> Rect {
    let usable_w = (canvas_w - card_w - BOARD_PAD_X * 2.0).max(0.0);
    let usable_h = (canvas_h - card_h - BOARD_PAD_Y * 2.0).max(0.0);
    let x = BOARD_PAD_X + nx.clamp(0.0, 1.0) * usable_w;
    let y = BOARD_PAD_Y + (ny * POSITION_UNIT).clamp(0.0, usable_h);
    Rect::new(x, y, card_w, card_h)
}

fn px_to_norm(
    x: f32,
    y: f32,
    card_w: f32,
    card_h: f32,
    canvas_w: f32,
    canvas_h: f32,
) -> (f32, f32) {
    let usable_w = (canvas_w - card_w - BOARD_PAD_X * 2.0).max(1.0);
    let usable_h = (canvas_h - card_h - BOARD_PAD_Y * 2.0).max(1.0);
    (
        ((x - BOARD_PAD_X) / usable_w).clamp(0.0, 1.0),
        (y - BOARD_PAD_Y).clamp(0.0, usable_h) / POSITION_UNIT,
    )
}

fn point_in_rect(px: f32, py: f32, r: Rect) -> bool {
    px >= r.x && px <= r.x + r.w && py >= r.y && py <= r.y + r.h
}

fn remove_dot_rect(card: Rect) -> Rect {
    Rect::new(card.x + card.w - 22.0, card.y + 4.0, 18.0, 18.0)
}

/// Paints a rotated rectangular sheet around `(cx, cy)` to create macOS Finder's fanned pile look.
fn fill_rotated_sheet(
    p: &mut Painter<'_>,
    cx: f32,
    cy: f32,
    w: f32,
    h: f32,
    angle_deg: f32,
    fill: Color,
) {
    let rad = angle_deg.to_radians();
    let cos = rad.cos();
    let sin = rad.sin();
    let hw = w * 0.5;
    let hh = h * 0.5;
    let corners = [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)];
    let mut path = Path::new();
    for (idx, (ox, oy)) in corners.iter().enumerate() {
        let px = cx + ox * cos - oy * sin;
        let py = cy + ox * sin + oy * cos;
        if idx == 0 {
            path.move_to(px, py);
        } else {
            path.line_to(px, py);
        }
    }
    path.close();
    p.fill_path(&path, FillRule::NonZero, fill);
}

/// Paints macOS Finder-style fanned rotated sheets behind a multi-file / multi-photo stack.
fn paint_macos_stack_fan(p: &mut Painter<'_>, card: Rect, theme: &Theme, count: usize) {
    if count <= 1 {
        return;
    }
    let cx = card.x + card.w * 0.5;
    let cy = card.y + card.h * 0.5;
    let sheet_w = card.w * 0.94;
    let sheet_h = card.h * 0.92;
    let paper_back = if theme.is_dark() {
        Color::hex(0x2B3245)
    } else {
        Color::hex(0xFFFEFA)
    };
    let paper_mid = if theme.is_dark() {
        Color::hex(0x23293A)
    } else {
        Color::hex(0xF7F4EC)
    };
    let rim = if theme.is_dark() {
        Color::hex(0x475569).alpha(0.75)
    } else {
        Color::hex(0xD6CEBF).alpha(0.95)
    };
    let shadow = if theme.is_dark() {
        Color::hex(0x0F172A).alpha(0.34)
    } else {
        Color::hex(0x3D2E18).alpha(0.14)
    };

    // Back-most tilted sheet (-8.5 deg, shifted slightly left)
    if count >= 3 {
        fill_rotated_sheet(p, cx - 10.0, cy + 5.0, sheet_w, sheet_h, -8.5, shadow);
        fill_rotated_sheet(
            p,
            cx - 10.0,
            cy + 2.0,
            sheet_w + 2.0,
            sheet_h + 2.0,
            -8.5,
            rim,
        );
        fill_rotated_sheet(p, cx - 10.0, cy + 2.0, sheet_w, sheet_h, -8.5, paper_mid);
    }

    // Second tilted sheet (+7.0 deg, shifted slightly right)
    fill_rotated_sheet(p, cx + 10.0, cy + 5.0, sheet_w, sheet_h, 7.0, shadow);
    fill_rotated_sheet(
        p,
        cx + 10.0,
        cy + 2.0,
        sheet_w + 2.0,
        sheet_h + 2.0,
        7.0,
        rim,
    );
    fill_rotated_sheet(p, cx + 10.0, cy + 2.0, sheet_w, sheet_h, 7.0, paper_back);
}

#[allow(clippy::too_many_lines)]
fn paint_non_photo_card(
    p: &mut Painter<'_>,
    item: &SharedTableItemInfo,
    r: Rect,
    hovered: bool,
    dragging: bool,
    landing_t: f32,
    taken_recently: bool,
) {
    let theme = *p.theme();
    let dark = theme.is_dark();
    let blue = brand_ink(&theme);
    let active = hovered || dragging;
    let (kind, badge) = classify_item_visual(item);
    let is_note = kind == TileVisualKind::Note;
    let is_book = matches!(kind, TileVisualKind::Pdf | TileVisualKind::Document);
    let is_audio = kind == TileVisualKind::Audio;
    let radius = if is_note { 6.0 } else { 10.0 };

    // Tactile multi-layer warm paper drop shadow (C scheme)
    let shadow_base = if active && !is_note {
        theme.accent
    } else if dark {
        Color::hex(0x000000)
    } else {
        Color::hex(0x3A2A14)
    };
    let lift_y = if dragging { 9.0 } else if hovered { 5.0 } else { 3.0 };
    for (spread, alpha) in [(4.5_f32, 0.045_f32), (2.2, 0.07), (0.8, 0.10)] {
        let mult = if dragging {
            1.45
        } else if hovered {
            1.2
        } else {
            1.0
        };
        p.rounded(
            Rect::new(
                r.x - spread * 0.4 + if dragging { 1.5 } else { 0.5 },
                r.y + lift_y + spread * 0.4,
                r.w + spread * 0.8,
                r.h + spread * 0.6,
            ),
            radius + spread * 0.4,
            shadow_base.alpha((alpha * mult).min(0.28)),
        );
    }

    // Card outer rim & tactile material surface
    let default_rim = if dark {
        theme.border_strong
    } else if is_note {
        Color::hex(0xE6CF6C)
    } else {
        Color::hex(0xDDD6C8)
    };
    let border = if active {
        theme.accent
    } else {
        default_rim.mix(theme.accent, (1.0 - landing_t) * 0.7)
    };
    p.rounded(r, radius, border);
    let inner = Rect::new(r.x + 1.0, r.y + 1.0, r.w - 2.0, r.h - 2.0);
    let inner_r = (radius - 1.0).max(2.0);

    if is_note {
        let stops = if dark {
            [
                ColorStop::new(Color::hex(0x342D1C), 0.0),
                ColorStop::new(Color::hex(0x302919), 0.52),
                ColorStop::new(Color::hex(0x2B2517), 1.0),
            ]
        } else {
            [
                ColorStop::new(Color::hex(0xFFF6B0), 0.0),
                ColorStop::new(Color::hex(0xFFF098), 0.52),
                ColorStop::new(Color::hex(0xFFE780), 1.0),
            ]
        };
        p.fill_gradient(inner, inner_r, GradientShape::Linear(168.), &stops);
        // Signature red pushpin centered near top edge of the sticky note
        let pin_x = r.x + r.w * 0.5;
        let pin_y = r.y + 9.0;
        p.rounded(
            Rect::new(pin_x - 4.0, pin_y - 2.5, 9.5, 9.5),
            4.8,
            Color::hex(0x52340B).alpha(0.26),
        );
        p.fill_gradient(
            Rect::new(pin_x - 4.5, pin_y - 4.5, 9.0, 9.0),
            4.5,
            GradientShape::Linear(135.),
            &[
                ColorStop::new(Color::hex(0xFF9E80), 0.0),
                ColorStop::new(Color::hex(0xEB431D), 0.45),
                ColorStop::new(Color::hex(0xB31E08), 1.0),
            ],
        );
        p.rounded(
            Rect::new(pin_x - 2.2, pin_y - 2.6, 2.2, 2.2),
            1.1,
            Color::hex(0xFFFFFF).alpha(0.85),
        );
    } else if dark {
        p.rounded(inner, inner_r, theme.surface);
    } else {
        p.fill_gradient(
            inner,
            inner_r,
            GradientShape::Linear(155.),
            &[
                ColorStop::new(Color::hex(0xFFFEFB), 0.0),
                ColorStop::new(Color::hex(0xFAF8F2), 1.0),
            ],
        );
    }

    // Editorial cobalt book-spine accent on PDFs & documents
    if is_book {
        p.fill_gradient(
            Rect::new(inner.x, inner.y, 5.0, inner.h),
            [inner_r, 0.0, 0.0, inner_r],
            GradientShape::Linear(180.),
            &[
                ColorStop::new(Color::hex(0x284EF5), 0.0),
                ColorStop::new(Color::hex(0x163AD1), 1.0),
            ],
        );
    } else if is_audio {
        // Retro cassette-inspired dual-tone header stripe on audio cards
        let split = inner.w * 0.56;
        p.rounded(
            Rect::new(inner.x, inner.y, split, 4.0),
            [inner_r, 0.0, 0.0, 0.0],
            Color::hex(0x2B2A28),
        );
        p.rounded(
            Rect::new(inner.x + split, inner.y, inner.w - split, 4.0),
            [0.0, inner_r, 0.0, 0.0],
            Color::hex(0xF05A28),
        );
    }

    let left_pad = if is_book { 14.0 } else { 11.0 };
    let x = r.x + left_pad;
    let inner_w = r.w - left_pad - 11.0;

    let ink = if is_note && !dark {
        Color::hex(0x24221C)
    } else {
        theme.foreground
    };
    let sub_ink = if is_note && !dark {
        Color::hex(0x745F2B)
    } else {
        theme.muted_foreground
    };
    let badge_ink = if is_note && !dark {
        Color::hex(0x8A6612)
    } else {
        blue
    };

    let badge_f = Font::ui(10.5).bold();
    let short_badge = truncate_to_width(p, badge_f, &badge, inner_w - 34.0);
    let meta_f = Font::ui(11.0);
    let title = item_display_title(item);

    if item.is_text {
        let text_top = if is_note { 22.0 } else { 38.0 };
        if !is_note {
            p.rounded(
                Rect::new(x, r.y + 10.0, 26.0, 26.0),
                7.0,
                theme.accent.alpha(0.11),
            );
            p.icon(
                type_icon(kind),
                Rect::new(x + 5.0, r.y + 15.0, 16.0, 16.0),
                blue,
            );
            p.text(badge_f, (x + 33.0, r.y + 15.0), short_badge, badge_ink);
        }
        let font = Font::ui(if is_note { 12.5 } else { 12.0 });
        let text = title.trim();
        let mut end = 0;
        for (i, ch) in text.char_indices() {
            if ch == '\n' || p.measure(font, &text[..i + ch.len_utf8()]) > inner_w {
                break;
            }
            end = i + ch.len_utf8();
        }
        p.text(font, (x, r.y + text_top), &text[..end], ink);
        let rest = text[end..].trim().replace(['\n', '\r'], " ");
        p.text(
            font,
            (x, r.y + text_top + 17.0),
            truncate_to_width(p, font, &rest, inner_w),
            ink,
        );
    } else {
        let icon_bg = if is_book {
            Color::hex(0x284EF5).alpha(0.12)
        } else if is_audio {
            Color::hex(0xF05A28).alpha(0.13)
        } else {
            theme.accent.alpha(0.11)
        };
        let icon_fg = if is_audio {
            Color::hex(0xD9481A)
        } else {
            blue
        };
        p.rounded(Rect::new(x, r.y + 11.0, 26.0, 26.0), 7.0, icon_bg);
        p.icon(
            type_icon(kind),
            Rect::new(x + 5.0, r.y + 16.0, 16.0, 16.0),
            icon_fg,
        );
        p.text(badge_f, (x + 33.0, r.y + 11.0), short_badge, icon_fg);
        p.text(
            meta_f,
            (x + 33.0, r.y + 25.0),
            format_bytes(item.total_bytes),
            sub_ink,
        );
        let font = Font::ui(12.0).bold();
        p.text(
            font,
            (x, r.y + 45.0),
            truncate_to_width(p, font, &title, inner_w),
            ink,
        );
    }

    // Minimal footer
    let (action, icon, color) = if taken_recently {
        (
            if item.is_text {
                "已复制"
            } else {
                "已拿取"
            },
            IconName::Check,
            Color::hex(0x059669),
        )
    } else if item.is_text {
        ("复制", IconName::Copy, badge_ink)
    } else if item.is_local {
        ("我放的", IconName::Monitor, sub_ink)
    } else if !item.source_online {
        ("离线", IconName::Monitor, sub_ink)
    } else if item.files.len() > 1 {
        ("全部拿取", IconName::Download, blue)
    } else {
        ("拿取", IconName::Download, blue)
    };
    let aw = p.measure(meta_f, action);
    let ax = x + inner_w - aw;
    let ay = r.y + r.h - 21.0;
    let owner = if item.owner_label.is_empty() {
        &item.source
    } else {
        &item.owner_label
    };
    let short_owner = truncate_to_width(p, meta_f, owner, inner_w - aw - 20.0);
    p.text(meta_f, (x, ay), &short_owner, sub_ink);
    p.icon(icon, Rect::new(ax - 15.0, ay + 1.0, 12.0, 12.0), color);
    p.text(meta_f, (ax, ay), action, color);
}

/// Fits the hero photo strictly inside the Polaroid print mat while preserving its exact
/// natural aspect ratio, so the visible frame stays inside `card` with zero stretching.
fn photo_image_rect(card: Rect, bmp: &Bitmap) -> Rect {
    let inset = 4.0_f32.min(card.w * 0.1).min(card.h * 0.1);
    let bottom = (inset + 4.0).min(card.h * 0.18);
    let well_x = card.x + inset;
    let well_y = card.y + inset;
    let well_w = (card.w - inset * 2.0).max(8.0);
    let well_h = (card.h - inset - bottom).max(8.0);
    let (bw, bh) = bmp.size();
    let aspect = bw.max(1) as f32 / bh.max(1) as f32;
    let (w, h) = if well_w / well_h > aspect {
        (well_h * aspect, well_h)
    } else {
        (well_w, well_w / aspect)
    };
    Rect::new(
        well_x + (well_w - w) * 0.5,
        well_y + (well_h - h) * 0.5,
        w.max(4.0),
        h.max(4.0),
    )
}

fn paint_photo_card_chrome(
    p: &mut Painter<'_>,
    r: Rect,
    hovered: bool,
    dragging: bool,
    landing_t: f32,
) {
    let theme = *p.theme();
    let dark = theme.is_dark();
    let active = hovered || dragging;

    // Tactile multi-layer warm photo print drop shadow
    let shadow_base = if dark {
        Color::hex(0x000000)
    } else {
        Color::hex(0x3A2914)
    };
    let lift_y = if dragging {
        9.0
    } else if hovered {
        5.5
    } else {
        3.5
    };
    for (spread, alpha) in [(4.5_f32, 0.05_f32), (2.2, 0.085), (0.8, 0.12)] {
        let mult = if dragging {
            1.45
        } else if hovered {
            1.2
        } else {
            1.0
        };
        p.rounded(
            Rect::new(
                r.x - spread * 0.35,
                r.y + lift_y + spread * 0.35,
                r.w + spread * 0.7,
                r.h + spread * 0.55,
            ),
            9.0 + spread * 0.35,
            shadow_base.alpha((alpha * mult).min(0.30)),
        );
    }

    // Polaroid mat stays strictly within `r` so visible frame and hit-test rect match 1:1.
    let rim_col = if active {
        theme.accent
    } else if landing_t < 0.98 {
        theme.accent.alpha(0.85)
    } else if dark {
        Color::hex(0x4E5B7A)
    } else {
        Color::hex(0xD8D0C1)
    };
    let mat_col = if dark {
        Color::hex(0x2F384E)
    } else {
        Color::hex(0xFFFEFA)
    };
    p.rounded(r, 9.0, rim_col);
    let stroke = if active { 2.0 } else { 1.0 };
    p.rounded(
        Rect::new(
            r.x + stroke,
            r.y + stroke,
            (r.w - stroke * 2.0).max(0.0),
            (r.h - stroke * 2.0).max(0.0),
        ),
        (9.0 - stroke).max(2.0),
        mat_col,
    );
}

fn paint_photo_tape_overlay(p: &mut Painter<'_>, r: Rect) {
    if p.theme().is_dark() || r.w < 88.0 {
        return;
    }
    let tw = (r.w * 0.36).clamp(34.0, 54.0);
    // Kept flush inside the top edge of `r` so it never extends past hit-test bounds.
    let tape = Rect::new(r.x + (r.w - tw) * 0.5, r.y + 0.5, tw, 9.0);
    p.fill_gradient(
        tape,
        2.0,
        GradientShape::Linear(82.),
        &[
            ColorStop::new(Color::hex(0xD8CEB2).alpha(0.84), 0.0),
            ColorStop::new(Color::hex(0xECE4CE).alpha(0.82), 0.45),
            ColorStop::new(Color::hex(0xDDD4B8).alpha(0.84), 1.0),
        ],
    );
}

fn paint_photo_card_overlay(
    p: &mut Painter<'_>,
    item: &SharedTableItemInfo,
    r: Rect,
    hovered: bool,
    dragging: bool,
    taken_recently: bool,
) {
    // Stack count badge in top-right (macOS pile indicator)
    if item.files.len() > 1 && !(item.is_local && hovered && !dragging) {
        let count_txt = format!("{}", item.files.len());
        let bf = Font::ui(10.0).bold();
        let bw = (p.measure(bf, &count_txt) + 12.0).max(22.0);
        let pill = Rect::new(r.x + r.w - bw - 5.0, r.y + 5.0, bw, 18.0);
        p.rounded(pill, 9.0, Color::hex(0x0F172A).alpha(0.76));
        let tw = p.measure(bf, &count_txt);
        p.text(
            bf,
            (pill.x + (pill.w - tw) * 0.5, pill.y + 3.0),
            &count_txt,
            Color::hex(0xFFFFFF),
        );
    }

    // Minimal bottom overlay ONLY when hovered OR when a remote photo offers 1-click download
    if hovered && !dragging {
        let scrim = Rect::new(r.x, r.y + r.h - 26.0, r.w, 26.0);
        p.rounded(scrim, 8.0, Color::hex(0x0F172A).alpha(0.68));
        let f = Font::ui(10.0).bold();
        if item.is_local {
            let title = truncate_to_width(p, f, &item_display_title(item), r.w - 14.0);
            let tw = p.measure(f, &title);
            p.text(
                f,
                (scrim.x + (scrim.w - tw) * 0.5, scrim.y + 6.5),
                &title,
                Color::hex(0xFFFFFF),
            );
        } else {
            let lbl = if taken_recently {
                "✓ 已拿取"
            } else if !item.source_online {
                "来源离线"
            } else if item.files.len() > 1 {
                "全部拿取"
            } else {
                "拿取"
            };
            let lw = p.measure(f, lbl);
            p.text(
                f,
                (scrim.x + (scrim.w - lw) * 0.5, scrim.y + 6.5),
                lbl,
                if taken_recently {
                    Color::hex(0x34D399)
                } else {
                    Color::hex(0xFFFFFF)
                },
            );
        }
    } else if !item.is_local && !dragging {
        // Subtle compact download pill at bottom-right so family members know they can click to take
        let lbl = if taken_recently {
            "✓"
        } else if item.files.len() > 1 {
            "全部拿取"
        } else {
            "拿取"
        };
        let f = Font::ui(9.5).bold();
        let bw = (p.measure(f, lbl) + 12.0).max(24.0);
        let pill = Rect::new(r.x + r.w - bw - 5.0, r.y + r.h - 23.0, bw, 18.0);
        let bg = if taken_recently {
            Color::hex(0x059669).alpha(0.92)
        } else {
            Color::hex(0x284EF5).alpha(0.90)
        };
        p.rounded(pill, 9.0, bg);
        let tw = p.measure(f, lbl);
        p.text(
            f,
            (pill.x + (pill.w - tw) * 0.5, pill.y + 3.0),
            lbl,
            Color::hex(0xFFFFFF),
        );
    }

    // Hover remove dot for local items
    if item.is_local && hovered && !dragging {
        let dot = remove_dot_rect(r);
        p.rounded(dot, 9.0, Color::hex(0xEF4444).alpha(0.92));
        p.icon(
            IconName::Close,
            Rect::new(dot.x + 3.0, dot.y + 3.0, 12.0, 12.0),
            Color::hex(0xFFFFFF),
        );
    }
}

fn paint_board(p: &mut Painter<'_>, dropping: bool) {
    let (width, height) = p.size();
    let theme = *p.theme();
    let dark = theme.is_dark();
    // Constant 1px inset so toggling `dropping` NEVER shifts layout by 1px.
    let border = if dropping {
        theme.accent
    } else if dark {
        theme.border
    } else {
        Color::hex(0xDFD8CA)
    };
    p.rounded(Rect::new(0.0, 0.0, width, height), 16.0, border);
    let inner = Rect::new(1.0, 1.0, (width - 2.0).max(0.0), (height - 2.0).max(0.0));
    if dark {
        p.rounded(inner, 15.0, theme.background);
    } else {
        // C-scheme warm sunlit linen/paper tabletop
        p.fill_gradient(
            inner,
            15.0,
            GradientShape::Linear(122.),
            &[
                ColorStop::new(Color::hex(0xF6F3EC), 0.0),
                ColorStop::new(Color::hex(0xF2EEE6), 0.52),
                ColorStop::new(Color::hex(0xEAE5DA), 1.0),
            ],
        );
        // Gentle square daylight bloom so falloff is completely seamless
        let side = width.max(height) * 0.95;
        p.fill_gradient(
            Rect::new((width - side) * 0.5, -side * 0.28, side, side),
            side * 0.5,
            GradientShape::Radial,
            &[
                ColorStop::new(Color::hex(0xFFFDFA).alpha(0.58), 0.0),
                ColorStop::new(Color::hex(0xFFFDFA).alpha(0.16), 0.55),
                ColorStop::new(Color::hex(0xFFFDFA).alpha(0.0), 1.0),
            ],
        );
    }

    let dot = if dark {
        theme.muted_foreground.alpha(0.16)
    } else {
        Color::hex(0x6E5F47).alpha(0.14)
    };
    let mut gy = 18.0;
    while gy < height - 10.0 {
        let mut gx = 18.0;
        while gx < width - 10.0 {
            p.rounded(Rect::new(gx, gy, 1.5, 1.5), 0.75, dot);
            gx += 24.0;
        }
        gy += 24.0;
    }
}

fn paint_empty_board(p: &mut Painter<'_>, has_circle: bool) {
    let (width, height) = p.size();
    let (cx, cy) = (width * 0.5, height * 0.5);
    let theme = *p.theme();
    for (offset, icon) in [
        (-35.0, IconName::Image),
        (35.0, IconName::FileText),
        (0.0, IconName::Upload),
    ] {
        let center = offset == 0.0;
        let ix = cx + offset - 24.0;
        let iy = cy - if center { 58.0 } else { 50.0 };
        p.rounded(
            Rect::new(ix, iy + 3.0, 48.0, 48.0),
            12.0,
            theme.accent.alpha(0.12),
        );
        p.rounded(
            Rect::new(ix, iy, 48.0, 48.0),
            12.0,
            if center { theme.accent } else { theme.border },
        );
        if !center {
            p.rounded(
                Rect::new(ix + 1.0, iy + 1.0, 46.0, 46.0),
                11.0,
                theme.surface,
            );
        }
        p.icon(
            icon,
            Rect::new(ix + 12.0, iy + 12.0, 24.0, 24.0),
            if center {
                theme.accent_foreground
            } else {
                brand_ink(&theme)
            },
        );
    }
    let hint = if has_circle {
        "成员可以自己来拿"
    } else {
        "请先在主窗口创建或加入茶几"
    };
    for (text, font, ty, color) in [
        (
            "随手把图片或文件放到茶几上",
            Font::ui(14.5).bold(),
            cy + 9.0,
            theme.foreground,
        ),
        (hint, Font::ui(11.5), cy + 34.0, theme.muted_foreground),
    ] {
        p.text(font, (cx - p.measure(font, text) * 0.5, ty), text, color);
    }
}

fn paint_transfer(p: &mut Painter<'_>, r: Rect, label: &str, fraction: f32) {
    let font = Font::ui(10.0).bold();
    let rect = Rect::new(r.x + 4.0, r.y + r.h - 26.0, r.w - 8.0, 22.0);
    p.rounded(rect, 7.0, Color::hex(0x18233B));
    let text = truncate_to_width(p, font, label, rect.w - 8.0);
    p.text(
        font,
        (rect.x + 4.0, rect.y + 3.0),
        text,
        Color::hex(0xFFFFFF),
    );
    if fraction > 0.0 {
        p.rounded(
            Rect::new(rect.x + 4.0, rect.y + 18.0, (rect.w - 8.0) * fraction, 2.0),
            1.0,
            p.theme().accent_foreground,
        );
    }
}

/// Renders the interactive tactile Spatial Coffee Table surface with full-bleed aspect-ratio photos
/// and macOS-style fanned stacks for multi-file bundles.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn render_coffee_table_canvas(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    circle_id: &str,
    height: f32,
    hovering_os_files: bool,
    drawer_edge: Option<Edge>,
    thumbs: &HashMap<String, Vec<Bitmap>>,
    board: &mut CoffeeTableBoardState,
    backend_tx: &tokio::sync::mpsc::UnboundedSender<UiCommand>,
    commands: &mut Vec<UiCommand>,
    feedback_out: &mut Option<String>,
) -> bool {
    if !circle_id.is_empty() && board.synced_circle != circle_id {
        circle_id.clone_into(&mut board.synced_circle);
        let _ = backend_tx.send(UiCommand::SyncTable(circle_id.to_owned()));
    }
    let mut items: Vec<&SharedTableItemInfo> = snap
        .shared_table_items
        .iter()
        .filter(|it| circle_id.is_empty() || it.circle_id == circle_id)
        .collect();

    items.sort_by_key(|it| {
        let key = item_storage_key(it);
        (
            board.dragging_key.as_ref() == Some(&key),
            board.optimistic_positions.contains_key(&key),
            it.revision.max(it.created_at_ms),
            key,
        )
    });
    let mut started_os_drag = false;
    ui.column().w_fill().children(|ui| {
        let sizes: Vec<_> = items
            .iter()
            .map(|item| {
                tile_visual_size(thumbs.get(&item_storage_key(item)).and_then(|v| v.first()))
            })
            .collect();
        let (grid, needed) = stable_grid(ui.available_width(), &items, &sizes, snap, board);
        if needed <= height {
            board.scroll_viewport = None;
        }
        let mut paint = |ui: &mut Ui<'_>| {
            started_os_drag = render_coffee_table_canvas_inner(
                ui,
                snap,
                &items,
                &grid,
                height.max(needed),
                hovering_os_files,
                drawer_edge,
                thumbs,
                board,
                backend_tx,
                commands,
                feedback_out,
            );
        };
        if needed > height {
            let ((), viewport) = ui.scroll().w_fill().h(height).children_with_response(paint);
            board.scroll_viewport = Some(viewport.rect());
        } else {
            paint(ui);
        }
    });
    started_os_drag
}

fn should_start_outbound_drag(
    local_ptr: Option<(f32, f32)>,
    press_start: (f32, f32),
    canvas_rect: Rect,
    drawer_edge: Option<Edge>,
    moved: bool,
) -> bool {
    if !moved {
        return false;
    }
    let Some((lx, ly)) = local_ptr else {
        return true;
    };
    if lx < 0.0 || lx > canvas_rect.w || ly < 0.0 || ly > canvas_rect.h {
        return true;
    }
    let dx = lx - press_start.0;
    let dy = ly - press_start.1;
    match drawer_edge {
        Some(Edge::Top) => dy > 24.0 && ly >= canvas_rect.h - 10.0,
        Some(Edge::Bottom) => dy < -24.0 && ly <= 10.0,
        Some(Edge::Left) => dx > 24.0 && lx >= canvas_rect.w - 10.0,
        Some(Edge::Right) => dx < -24.0 && lx <= 10.0,
        None => false,
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn render_coffee_table_canvas_inner(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    items: &[&SharedTableItemInfo],
    grid: &[Rect],
    height: f32,
    hovering_os_files: bool,
    drawer_edge: Option<Edge>,
    thumbs: &HashMap<String, Vec<Bitmap>>,
    board: &mut CoffeeTableBoardState,
    backend_tx: &tokio::sync::mpsc::UnboundedSender<UiCommand>,
    commands: &mut Vec<UiCommand>,
    feedback_out: &mut Option<String>,
) -> bool {
    let now = Instant::now();
    board
        .taken_at
        .retain(|_, at| now.saturating_duration_since(*at) < TAKEN_BADGE_TTL);

    let mut needs_landing_repaint = false;
    for item in items {
        let key = item_storage_key(item);
        let seen = *board.first_seen.entry(key).or_insert(now);
        if now.saturating_duration_since(seen).as_secs_f32() * 1000.0 < LANDING_ANIM_MS {
            needs_landing_repaint = true;
        }
    }
    if needs_landing_repaint {
        ui.request_repaint();
    }

    let pointer_abs = ui.pointer();
    let prev_rect = board.last_canvas_rect;
    let local_ptr_prev = pointer_abs.map(|(px, py)| (px - prev_rect.x, py - prev_rect.y));

    let mut card_rects: Vec<(String, Rect)> = Vec::with_capacity(items.len());
    let mut anim_rects: Vec<Rect> = Vec::with_capacity(items.len());
    let mut hovered_key: Option<String> = None;
    let mut overlay_resp = None;

    ui.stack().w_fill().h(height).children(|ui| {
        // Compute one ordered set of rectangles for paint, hover and hit testing.
        let _ = ui.canvas(Sizing::FILL, height).rounded(12).paint(|p| {
            let (w, h) = p.size();
            if w <= 1.0 || h <= 1.0 {
                return;
            }
            paint_board(p, hovering_os_files);

            for (idx, item) in items.iter().enumerate() {
                let key = item_storage_key(item);
                let (cw, ch) = (grid[idx].w, grid[idx].h);
                let (nx, ny) = if board.dragging_key.as_deref() == Some(key.as_str()) {
                    board.live_norm_pos
                } else if let Some([ox, oy]) = board.optimistic_positions.get(&key).map(|p| p.pos) {
                    (ox, oy)
                } else if let Some(&[sx, sy]) = snap.table_item_positions.get(&key) {
                    (sx, sy)
                } else {
                    card_rects.push((key, grid[idx]));
                    continue;
                };
                card_rects.push((key, norm_to_card_rect(nx, ny, cw, ch, w, h)));
            }

            let landing_offsets: Vec<f32> = items
                .iter()
                .enumerate()
                .map(|(idx, _)| {
                    let (key, _) = &card_rects[idx];
                    let landing_t = board.first_seen.get(key).map_or(1.0, |at| {
                        (now.saturating_duration_since(*at).as_secs_f32() * 1000.0
                            / LANDING_ANIM_MS)
                            .clamp(0.0, 1.0)
                    });
                    -(1.0 - ease_out_back(landing_t)) * 12.0
                })
                .collect();

            if let Some((lx, ly)) = local_ptr_prev {
                for (idx, (key, base)) in card_rects.iter().enumerate().rev() {
                    let drop_y = landing_offsets[idx];
                    // Include the 2.5px hover lift for the currently hovered card so its top rim
                    // stays stable and blocks cards underneath it.
                    let extra_top = if board.hovered_key.as_deref() == Some(key.as_str()) {
                        2.5
                    } else {
                        0.0
                    };
                    let hit_rect = Rect::new(
                        base.x,
                        base.y + drop_y - extra_top,
                        base.w,
                        base.h + extra_top,
                    );
                    if point_in_rect(lx, ly, hit_rect) {
                        hovered_key = Some(key.clone());
                        break;
                    }
                }
            }
            board.hovered_key.clone_from(&hovered_key);

            for (idx, _) in items.iter().enumerate() {
                let (key, base) = &card_rects[idx];
                let dragging = board.dragging_key.as_deref() == Some(key.as_str());
                let hovered =
                    board.dragging_key.is_none() && hovered_key.as_deref() == Some(key.as_str());
                let lift_y = if dragging {
                    -6.0
                } else if hovered {
                    -2.5
                } else {
                    0.0
                };
                let drop_y = landing_offsets[idx];
                anim_rects.push(Rect::new(base.x, base.y + lift_y + drop_y, base.w, base.h));
            }

            if items.is_empty() && !hovering_os_files {
                paint_empty_board(p, !snap.circles.is_empty());
            }
        });

        // Paint and hit-test in the same order. Interleaving each card's layers
        // keeps a photo or its controls from covering a file dragged above it.
        for ((item, (key, _)), &r) in items.iter().zip(&card_rects).zip(&anim_rects) {
            let dragging = board.dragging_key.as_deref() == Some(key.as_str());
            let hovered =
                board.dragging_key.is_none() && hovered_key.as_deref() == Some(key.as_str());
            let landing_t = board.first_seen.get(key).map_or(1.0, |at| {
                (now.saturating_duration_since(*at).as_secs_f32() * 1000.0 / LANDING_ANIM_MS)
                    .clamp(0.0, 1.0)
            });
            let taken = board.taken_at.contains_key(key);
            let has_photo = thumbs.get(key).is_some_and(|v| !v.is_empty());

            ui.key(key, |ui| {
                ui.canvas(Sizing::FILL, height).paint(|p| {
                    let theme = *p.theme();
                    // Draw macOS-style fanned tilted sheets behind multi-file stacks
                    if item.files.len() > 1 {
                        paint_macos_stack_fan(p, r, &theme, item.files.len());
                    }

                    if has_photo {
                        paint_photo_card_chrome(p, r, hovered, dragging, landing_t);
                    } else {
                        paint_non_photo_card(p, item, r, hovered, dragging, landing_t, taken);
                    }
                });
                if let Some(bitmaps) = thumbs.get(key)
                    && let Some(hero) = bitmaps.first()
                {
                    // If stack has 2nd/3rd real photos, peek them slightly behind left/right of hero!
                    if let Some(back_left) = bitmaps.get(1) {
                        let bw = (r.w * 0.80).max(52.0);
                        let bh = (r.h * 0.80).max(52.0);
                        ui.container(
                            Style::column()
                                .absolute()
                                .left((r.x - STACK_PAD).max(2.0))
                                .top(r.y + (r.h - bh) * 0.5 + 3.0)
                                .w(bw)
                                .h(bh)
                                .rounded(8)
                                .overflow_hidden(),
                        )
                        .children(|ui| {
                            ui.image(back_left).size(bw, bh);
                        });
                    }
                    if let Some(back_right) = bitmaps.get(2) {
                        let bw = (r.w * 0.80).max(52.0);
                        let bh = (r.h * 0.80).max(52.0);
                        ui.container(
                            Style::column()
                                .absolute()
                                .left(r.x + r.w - bw + STACK_PAD)
                                .top(r.y + (r.h - bh) * 0.5 + 2.0)
                                .w(bw)
                                .h(bh)
                                .rounded(8)
                                .overflow_hidden(),
                        )
                        .children(|ui| {
                            ui.image(back_right).size(bw, bh);
                        });
                    }

                    // Natural-aspect-ratio hero photo inset cleanly inside the Polaroid print mat.
                    let img_r = photo_image_rect(r, hero);
                    ui.container(
                        Style::column()
                            .absolute()
                            .left(img_r.x)
                            .top(img_r.y)
                            .w(img_r.w)
                            .h(img_r.h)
                            .rounded(6)
                            .overflow_hidden(),
                    )
                    .children(|ui| {
                        ui.image(hero).size(img_r.w, img_r.h);
                    });
                }
                ui.canvas(Sizing::FILL, height).paint(|p| {
                    if has_photo {
                        if item.files.len() <= 1 {
                            paint_photo_tape_overlay(p, r);
                        }
                        paint_photo_card_overlay(p, item, r, hovered, dragging, taken);
                    } else if item.is_local && hovered && !dragging {
                        let dot = remove_dot_rect(r);
                        p.rounded(dot, 9.0, Color::hex(0xEF4444).alpha(0.92));
                        p.icon(
                            IconName::Close,
                            Rect::new(dot.x + 3.0, dot.y + 3.0, 12.0, 12.0),
                            Color::hex(0xFFFFFF),
                        );
                    }
                    if let Some(label) = &item.transfer_label {
                        paint_transfer(p, r, label, item.transfer_fraction);
                    }
                });
            });
        }

        // A single transparent overlay owns all pointer input and the drop halo.
        let resp = ui
            .canvas(Sizing::FILL, height)
            .rounded(12)
            .track_pointer()
            .paint(|p| {
                let (w, h) = p.size();
                if w <= 1.0 || h <= 1.0 {
                    return;
                }
                let theme = *p.theme();

                if hovering_os_files {
                    p.rounded(
                        Rect::new(2.0, 2.0, (w - 4.0).max(0.0), (h - 4.0).max(0.0)),
                        10.0,
                        theme.accent.alpha(0.08),
                    );
                    let (cx, cy) = local_ptr_prev
                        .filter(|(lx, ly)| *lx >= 0.0 && *ly >= 0.0 && *lx <= w && *ly <= h)
                        .unwrap_or((w * 0.5, h * 0.5));
                    p.circle((cx, cy), 28.0, 2.0, theme.accent.alpha(0.75));
                    let lbl = "松手放到这个位置";
                    let lf = Font::ui(11.5).bold();
                    let lw = p.measure(lf, lbl);
                    let pill_w = lw + 18.0;
                    let pill_x = (cx - pill_w * 0.5).clamp(12.0, (w - pill_w - 12.0).max(12.0));
                    let pill_y = (cy + 34.0).min(h - 32.0);
                    p.rounded(Rect::new(pill_x, pill_y, pill_w, 22.0), 11.0, theme.accent);
                    p.text(
                        lf,
                        (pill_x + 9.0, pill_y + 4.5),
                        lbl,
                        theme.accent_foreground,
                    );
                } else if board.moved
                    && let Some(ref drag_key) = board.dragging_key
                    && let Some(drag_item) =
                        items.iter().find(|it| item_storage_key(it) == *drag_key)
                    && !drag_item.is_text
                {
                    let hint = if !unbezel_platform::SUPPORTS_FILE_DRAG {
                        "点击卡片下载文件"
                    } else if !drag_item.local_paths.is_empty()
                        || (drag_item.source_online
                            && (!drag_item.is_local || drag_item.circle_id.starts_with("tea:")))
                    {
                        "拖到桌面或文件夹，松开即可保存"
                    } else {
                        "源文件已移动或来源离线"
                    };
                    let hf = Font::ui(11.0).bold();
                    let hw = p.measure(hf, hint);
                    let pw = hw + 20.0;
                    let px = ((w - pw) * 0.5).max(8.0);
                    let py = (h - 28.0).max(6.0);
                    p.rounded(
                        Rect::new(px, py, pw, 22.0),
                        11.0,
                        Color::hex(0x0F172A).alpha(0.76),
                    );
                    p.text(hf, (px + 10.0, py + 4.5), hint, Color::hex(0xF8FAFC));
                }
            });
        overlay_resp = Some(resp);
    });

    let Some(resp) = overlay_resp else {
        return false;
    };

    let canvas_rect = resp.rect();
    board.last_canvas_rect = canvas_rect;
    let local_ptr = pointer_abs.map(|(px, py)| (px - canvas_rect.x, py - canvas_rect.y));

    // Hit-test against the actually painted animated rects so landing/hover motion never
    // allows clicks through a visible foreground card onto cards underneath.
    let hit_index = local_ptr.and_then(|(lx, ly)| {
        anim_rects
            .iter()
            .enumerate()
            .rev()
            .find(|(_, rect)| point_in_rect(lx, ly, **rect))
            .map(|(i, _)| i)
    });

    if resp.secondary_clicked() {
        board.menu_key = hit_index.map(|idx| card_rects[idx].0.clone());
    }
    if let Some(idx) = card_rects
        .iter()
        .position(|(key, _)| Some(key) == board.menu_key.as_ref())
    {
        let (key, rect) = &card_rects[idx];
        let item = items[idx];
        let _ = ui.context_menu(&resp).children(|ui| {
            if item.is_text {
                if ui.menu_item("复制全文").icon(IconName::Copy).clicked() {
                    ui.copy_text(&item.text);
                    board.taken_at.insert(key.clone(), now);
                }
            } else {
                if item.files.len() == 1
                    && (item.source_online || !item.local_paths.is_empty())
                    && ui.menu_item("另存为…").icon(IconName::FolderOpen).clicked()
                {
                    crate::table_drag::save_as(item, backend_tx.clone());
                }
                if !item.is_local
                    && ui
                        .menu_item(if item.source_online {
                            "下载到本机"
                        } else {
                            "来源离线"
                        })
                        .icon(IconName::Download)
                        .disabled(!item.source_online)
                        .clicked()
                {
                    commands.push(UiCommand::TakeTableItem {
                        circle_id: item.circle_id.clone(),
                        payload_id: item.id,
                        from: item.source.clone(),
                    });
                }
                if let Some(path) = item.local_paths.first() {
                    if ui
                        .menu_item(if cfg!(target_os = "macos") {
                            "在访达中显示"
                        } else {
                            "打开所在位置"
                        })
                        .icon(IconName::FolderOpen)
                        .clicked()
                    {
                        commands.push(UiCommand::RevealTablePath(path.into()));
                    }
                    if ui.menu_item("复制本地路径").clicked() {
                        ui.copy_text(item.local_paths.join("\n"));
                    }
                }
                if ui.menu_item("复制文件名").icon(IconName::Copy).clicked() {
                    ui.copy_text(item.files.join("\n"));
                }
            }
            ui.menu_separator();
            if ui.menu_item("置于顶层").icon(IconName::Layers).clicked() {
                let (x, y) =
                    px_to_norm(rect.x, rect.y, rect.w, rect.h, canvas_rect.w, canvas_rect.h);
                board.stage_position(item, [x, y]);
                commands.push(UiCommand::SetTableItemPosition {
                    key: key.clone(),
                    x,
                    y,
                });
            }
            if item.is_local && ui.menu_item("从茶几撤回").danger().clicked() {
                commands.push(UiCommand::RemoveTableItem {
                    from: item.source.clone(),
                    circle_id: item.circle_id.clone(),
                    payload_id: item.id,
                });
            }
        });
    }

    if board.menu_key.is_none() && !board.synced_circle.is_empty() {
        let _ = ui.context_menu(&resp).children(|ui| {
            if ui.menu_item("重新同步茶几").clicked() {
                commands.push(UiCommand::SyncTable(board.synced_circle.clone()));
            }
            if !items.is_empty()
                && ui
                    .menu_item("整理当前茶几")
                    .icon(IconName::Layers)
                    .clicked()
            {
                commands.push(UiCommand::ClearTableItemPositions {
                    circle_id: board.synced_circle.clone(),
                });
            }
        });
    }
    if board.dragging_key.is_some() {
        ui.set_cursor(CursorIcon::Grabbing);
    } else if resp.hovered() && hit_index.is_some() {
        ui.set_cursor(CursorIcon::Grab);
    }

    let pressed_now = resp.pressed();
    if pressed_now && !board.was_pressed {
        if let (Some((lx, ly)), Some(idx)) = (local_ptr, hit_index) {
            let item = items[idx];
            let (key, base_rect) = &card_rects[idx];
            let painted_rect = anim_rects[idx];

            if item.is_local && point_in_rect(lx, ly, remove_dot_rect(painted_rect)) {
                board.optimistic_positions.remove(key);
                commands.push(UiCommand::RemoveTableItem {
                    from: item.source.clone(),
                    circle_id: item.circle_id.clone(),
                    payload_id: item.id,
                });
                *feedback_out = Some(format!("已从茶几撤回「{}」", item_display_title(item)));
                board.was_pressed = true;
                return false;
            }

            // Wait for release even over the action label so the entire card is draggable.
            // Anchor drag offset and normalized position to `base_rect` so hover/landing lift
            // never shifts saved tabletop coordinates upward.
            board.dragging_key = Some(key.clone());
            board.grab_offset_px = (lx - base_rect.x, ly - base_rect.y);
            board.press_start_px = (lx, ly);
            board.live_norm_pos = px_to_norm(
                base_rect.x,
                base_rect.y,
                base_rect.w,
                base_rect.h,
                canvas_rect.w,
                canvas_rect.h,
            );
            board.moved = false;
        }
    } else if pressed_now && let Some(drag_key) = board.dragging_key.clone() {
        if let Some((lx, ly)) = local_ptr {
            let dist_sq =
                (lx - board.press_start_px.0).powi(2) + (ly - board.press_start_px.1).powi(2);
            if dist_sq > 20.0 {
                board.moved = true;
            }
            if board.moved {
                let (cw, ch) = card_rects
                    .iter()
                    .find(|(k, _)| *k == drag_key)
                    .map_or((FILE_CARD_W, FILE_CARD_H), |(_, r)| (r.w, r.h));
                let nx_px = lx - board.grab_offset_px.0;
                let ny_px = ly - board.grab_offset_px.1;
                board.live_norm_pos =
                    px_to_norm(nx_px, ny_px, cw, ch, canvas_rect.w, canvas_rect.h);
            }
        }
        // The scroll content can be much taller than the window. Hand off at the
        // visible edge, keeping card positioning in the full canvas coordinates.
        let viewport = board.scroll_viewport.unwrap_or(canvas_rect);
        let offset = (canvas_rect.x - viewport.x, canvas_rect.y - viewport.y);
        if should_start_outbound_drag(
            local_ptr.map(|(x, y)| (x + offset.0, y + offset.1)),
            (
                board.press_start_px.0 + offset.0,
                board.press_start_px.1 + offset.1,
            ),
            viewport,
            drawer_edge,
            board.moved,
        ) && let Some(item) = items.iter().find(|it| item_storage_key(it) == drag_key)
            && !item.is_text
        {
            board.dragging_key = None;
            board.moved = false;
            board.was_pressed = true;
            match crate::table_drag::start(item, backend_tx) {
                Ok(()) => return true,
                Err(e) => {
                    *feedback_out = Some(format!("无法拖出：{e}"));
                    return false;
                }
            }
        }
    } else if (!pressed_now || resp.released())
        && let Some(key) = board.dragging_key.take()
    {
        if board.moved {
            let [nx, ny] = [board.live_norm_pos.0, board.live_norm_pos.1];
            if let Some(item) = items.iter().find(|it| item_storage_key(it) == key) {
                board.stage_position(item, [nx, ny]);
            }
            commands.push(UiCommand::SetTableItemPosition { key, x: nx, y: ny });
        } else if let Some(idx) = hit_index
            && let Some(item) = items.get(idx).filter(|it| item_storage_key(it) == key)
        {
            if item.is_text {
                ui.copy_text(&item.text);
                board.taken_at.insert(key, now);
                *feedback_out = Some("已复制便签文字到本机剪贴板".to_owned());
            } else if !item.is_local && item.source_online {
                commands.push(UiCommand::TakeTableItem {
                    circle_id: item.circle_id.clone(),
                    payload_id: item.id,
                    from: item.source.clone(),
                });
                let msg = if item.files.len() > 1 {
                    format!("正在下载 {} 个文件到默认接收目录", item.files.len())
                } else {
                    format!("正在下载「{}」到默认接收目录", item_display_title(item))
                };
                *feedback_out = Some(msg);
            }
        }
        board.moved = false;
    }

    board.was_pressed = pressed_now;
    false
}

/// Paints the edge-anchored compact pill using fixed pixel dimensions so it NEVER stretches
/// during 1-frame macOS `set_window_size` transitions.
#[allow(clippy::too_many_lines)]
fn paint_edge_pill(p: &mut Painter<'_>, edge: Edge, item_count: usize) {
    let (w, h) = p.size();
    if w <= 1.0 || h <= 1.0 {
        return;
    }
    let theme = *p.theme();
    let r = compact_pill_rect(edge, w, h);
    let radius = match edge {
        Edge::Top | Edge::Bottom => (r.h * 0.5).min(16.0),
        Edge::Left | Edge::Right => (r.w * 0.5).min(16.0),
    };

    let fill = theme.surface.alpha(0.94);
    let border = theme.border;
    let ink = theme.foreground;
    let blue = brand_ink(&theme);

    p.rounded(
        Rect::new(r.x, r.y + 2.0, r.w, r.h),
        radius,
        Color::hex(0x0F172A).alpha(if theme.is_dark() { 0.36 } else { 0.12 }),
    );
    p.rounded(
        Rect::new(r.x - 1.0, r.y - 1.0, r.w + 2.0, r.h + 2.0),
        radius + 1.0,
        border,
    );
    p.rounded(r, radius, fill);

    match edge {
        Edge::Top | Edge::Bottom => {
            let cy = r.y + r.h * 0.5;
            p.icon(
                IconName::Coffee,
                Rect::new(r.x + 11.0, cy - 7.5, 15.0, 15.0),
                blue,
            );
            let font = Font::ui(12.0).bold();
            let label = if item_count > 0 {
                format!("共享茶几 · {item_count}")
            } else {
                "共享茶几".to_owned()
            };
            p.text(font, (r.x + 31.0, cy - 7.5), &label, ink);
            p.icon(
                if edge == Edge::Top {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronUp
                },
                Rect::new(r.x + r.w - 22.0, cy - 6.5, 13.0, 13.0),
                theme.muted_foreground,
            );
        }
        Edge::Left | Edge::Right => {
            let cx = r.x + r.w * 0.5;
            p.icon(
                IconName::Coffee,
                Rect::new(cx - 7.5, r.y + 12.0, 15.0, 15.0),
                blue,
            );
            let font = Font::ui(11.5).bold();
            for (idx, ch) in ["共", "享", "茶", "几"].iter().enumerate() {
                let cw = p.measure(font, ch);
                p.text(
                    font,
                    (cx - cw * 0.5, r.y + 33.0 + (idx as f32) * 16.0),
                    ch,
                    ink,
                );
            }
            if item_count > 0 {
                let badge = format!("{item_count}");
                let bf = Font::ui(10.0).bold();
                let bw = (p.measure(bf, &badge) + 10.0).max(20.0);
                p.rounded(
                    Rect::new(cx - bw * 0.5, r.y + r.h - 26.0, bw, 18.0),
                    9.0,
                    theme.accent,
                );
                let tw = p.measure(bf, &badge);
                p.text(
                    bf,
                    (cx - tw * 0.5, r.y + r.h - 23.0),
                    &badge,
                    theme.accent_foreground,
                );
            }
        }
    }
}

fn paint_handle(
    p: &mut Painter<'_>,
    state: &TableDrawerState,
    mode: DrawerMode,
    count: usize,
    progress: f32,
) {
    let (w, h) = p.size();
    let (_, _, expected_w, expected_h) = drawer_window_bounds(state.edge, None, state.frame);
    if (w - expected_w).abs() > 1.0 || (h - expected_h).abs() > 1.0 {
        // Do not stretch a compact handle during the native resize handoff.
        return;
    }
    let theme = *p.theme();
    let unread = !state.unread.is_empty();
    let cy = h * 0.5;
    let dot = |p: &mut Painter<'_>, x, y| {
        p.rounded(
            Rect::new(x - 3.0, y - 3.0, 6.0, 6.0),
            3.0,
            brand_ink(&theme),
        );
    };
    match state.frame {
        DrawerFrame::Idle => {
            let vertical = matches!(state.edge, Edge::Left | Edge::Right);
            if mode == DrawerMode::Minimal {
                let len = if unread { 38.0 } else { 48.0 };
                let line = if vertical {
                    Rect::new(w * 0.5 - 2.0, cy - 24.0, 4.0, len)
                } else {
                    Rect::new(w * 0.5 - 24.0, cy - 2.0, len, 4.0)
                };
                p.rounded(line, 2.0, theme.foreground.alpha(0.34));
            }
            if unread {
                let d = if mode == DrawerMode::Minimal {
                    21.0
                } else {
                    0.0
                };
                if vertical {
                    dot(p, w * 0.5, cy + d);
                } else {
                    dot(p, w * 0.5 + d, cy);
                }
            }
        }
        DrawerFrame::Always => {
            paint_edge_pill(p, state.edge, count);
            if unread {
                dot(p, 26.0, 10.0);
            }
        }
        DrawerFrame::Peek | DrawerFrame::Drag | DrawerFrame::Notice => {
            let dragging = state.frame == DrawerFrame::Drag;
            let label = if dragging {
                "拖到共享茶几".to_owned()
            } else if let Some((_, summary, _)) = &state.notice {
                summary.clone()
            } else if count > 0 {
                format!("茶几 · {count}")
            } else {
                "共享茶几".to_owned()
            };
            let inset = 1.0 - ease_out_back(progress);
            let pad_x = (3.0 + (w - 48.0) * 0.5 * inset).max(1.0);
            let pad_y = (3.0 + (cy - 5.0) * inset).max(2.0);
            let radius = cy - pad_y;
            let rect = Rect::new(pad_x, pad_y, w - pad_x * 2.0, h - pad_y * 2.0);
            let outline = if dragging {
                theme.accent.alpha(0.8)
            } else {
                theme.border.alpha(0.75)
            };
            p.rounded(
                Rect::new(rect.x, rect.y + 2.0, rect.w, rect.h),
                radius,
                Color::hex(0x0F172A).alpha(0.09),
            );
            p.rounded(
                Rect::new(rect.x - 1.0, rect.y - 1.0, rect.w + 2.0, rect.h + 2.0),
                radius + 1.0,
                outline,
            );
            p.rounded(rect, radius, theme.surface.alpha(0.94));
            let opacity = ((progress - 0.25) * 3.0).clamp(0.0, 1.0);
            let font = Font::ui(if dragging { 13.0 } else { 12.0 }).bold();
            let label = truncate_to_width(p, font, &label, w - 54.0);
            let x = ((w - p.measure(font, &label) - 21.0) * 0.5).max(10.0);
            p.icon(
                IconName::Coffee,
                Rect::new(x, cy - 7.5, 15.0, 15.0),
                brand_ink(&theme).alpha(opacity),
            );
            p.text(
                font,
                (x + 21.0, cy - 7.5),
                label,
                theme.foreground.alpha(opacity),
            );
            if unread && !dragging && progress >= 0.5 {
                dot(p, w - 12.0, cy);
            }
        }
        DrawerFrame::Expanded => {}
    }
}

fn render_collapsed_peek_handle(ui: &mut Ui<'_>, snap: &AppSnapshot, state: &mut TableDrawerState) {
    let mode = snap.table_drawer_mode;
    let count = snap
        .shared_table_items
        .iter()
        .filter(|it| it.circle_id == state.circle_id)
        .count();
    let progress = (state.frame_since.elapsed().as_secs_f32() / 0.18).min(1.0);
    if progress < 1.0
        && matches!(
            state.frame,
            DrawerFrame::Peek | DrawerFrame::Drag | DrawerFrame::Notice
        )
    {
        ui.request_repaint();
    }
    let resp = ui
        .canvas(Sizing::FILL, Sizing::FILL)
        .track_pointer()
        .paint(|p| {
            paint_handle(p, state, mode, count, progress);
        });
    if state.frame == DrawerFrame::Idle && mode == DrawerMode::Smart {
        return;
    }
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    if resp.clicked() {
        if let Some((id, _, _)) = &state.notice {
            state.circle_id.clone_from(id);
        }
        state.begin_expand_transient(Instant::now());
        ui.request_repaint();
    }
}

/// Renders the smooth flicker-free sliding drawer transition while `0.0 < anim_t < 0.96`.
fn render_sliding_drawer_frame(ui: &mut Ui<'_>, state: &TableDrawerState, item_count: usize) {
    let t = if state.expanded {
        ease_out_cubic(state.anim_t)
    } else {
        1.0 - ease_out_cubic(1.0 - state.anim_t)
    };
    let edge = state.edge;

    let _ = ui.canvas(Sizing::FILL, Sizing::FILL).paint(|p| {
        let (w, h) = p.size();
        if w <= 1.0 || h <= 1.0 {
            return;
        }
        // Avoid drawing a full-size panel into the old native frame.
        let min_expanded = match edge {
            Edge::Top | Edge::Bottom => w < 240.0 || h < 120.0,
            Edge::Left | Edge::Right => w < 120.0 || h < 220.0,
        };
        if min_expanded {
            return;
        }

        let theme = *p.theme();
        if let Some(color) = state.top_drop_background() {
            p.rect(Rect::new(0.0, 0.0, w, h), color);
        }
        let start = if state.floating.is_some() {
            Rect::new((w - 166.0) * 0.5, (h - 32.0) * 0.5, 166.0, 32.0)
        } else {
            compact_pill_rect(edge, w, h)
        };
        let end = Rect::new(4.0, 4.0, (w - 8.0).max(1.0), (h - 8.0).max(1.0));
        let panel = Rect::new(
            start.x + (end.x - start.x) * t,
            start.y + (end.y - start.y) * t,
            start.w + (end.w - start.w) * t,
            start.h + (end.h - start.h) * t,
        );

        let radius = 16.0;
        p.rounded(
            Rect::new(panel.x, panel.y + 3.0, panel.w, panel.h),
            radius,
            Color::hex(0x0F172A).alpha(0.14 * t + 0.08),
        );
        p.rounded(
            Rect::new(panel.x - 1.0, panel.y - 1.0, panel.w + 2.0, panel.h + 2.0),
            radius + 1.0,
            theme.border_strong,
        );
        p.rounded(panel, radius, theme.surface);

        if panel.w > 180.0 && panel.h > 64.0 {
            let f = Font::ui(12.5).bold();
            let lbl = if item_count > 0 {
                format!("共享茶几 · {item_count} 项")
            } else {
                "共享茶几".to_owned()
            };
            p.text(
                f,
                (panel.x + 16.0, panel.y + 14.0),
                &lbl,
                theme.foreground.alpha(t.max(0.25)),
            );
        }
    });
}

/// Renders the floating edge drawer window with flicker-free expand/collapse animation,
/// full-bleed aspect-ratio image cards, and macOS fanned stacking.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn render_table_drawer(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    thumbs: &HashMap<String, Vec<Bitmap>>,
    state: &mut TableDrawerState,
    backend_tx: &tokio::sync::mpsc::UnboundedSender<UiCommand>,
    commands: &mut Vec<UiCommand>,
    open_full_table: &mut bool,
    close_drawer: &mut bool,
) {
    state.sync_from_snapshot(snap);

    let hovering_files = ui.files_hovering() && !snap.circles.is_empty();
    if hovering_files && !state.expanded {
        state.begin_expand_transient(Instant::now());
    }

    let display = snap.local_device.as_ref().map(|d| d.display);
    let (win_w, win_h) = ui.window_size();

    let mode = snap.table_drawer_mode;
    let now = Instant::now();
    let over = state.edge_inside
        || (ui.pointer().is_some()
            && state.frame != DrawerFrame::Expanded
            && !(state.frame == DrawerFrame::Idle && mode == DrawerMode::Smart));
    if let Some(delay) = state.update_hover(now, over, mode) {
        ui.request_repaint_after(delay);
    }

    let window_ready_for_expand = match state.edge {
        Edge::Top | Edge::Bottom => win_w >= 240.0 && win_h >= 120.0,
        Edge::Left | Edge::Right => win_w >= 120.0 && win_h >= 220.0,
    };

    if !state.expanded || window_ready_for_expand {
        let still_animating = state.advance_animation(now);
        if still_animating {
            ui.request_repaint();
        }
    } else {
        state.last_frame_at = now;
        ui.request_repaint();
    }

    // Resize the native hit area too. A hidden handle must never swallow clicks.
    let frame = state.target_frame(mode);
    if frame != DrawerFrame::Expanded && snap.automatic_drawer_edge().is_none() {
        *close_drawer = true;
        return;
    }
    if let Some(FloatingPlacement::Pending(placement)) = state.floating
        && frame == DrawerFrame::Expanded
    {
        let (sw, sh) = logical_screen_size(display);
        let fallback = Rect::new(0.0, 0.0, sw, sh);
        let rect = match placement {
            DrawerPlacement::Pointer(point) => {
                #[cfg(windows)]
                let point = drawer_pointer(ui).unwrap_or(point);
                let area = ui.monitors().iter()
                    .find(|monitor| monitor.bounds.contains(point.0, point.1))
                    .map_or(fallback, |monitor| monitor.work_area);
                state.floating = Some(FloatingPlacement::Placed);
                floating_bounds(point, area)
            }
            DrawerPlacement::Top { monitor, fraction } => {
                let area = ui.monitors().get(monitor).map_or(fallback, |m| m.work_area);
                state.floating = None;
                top_drop_bounds(area, fraction)
            }
        };
        ui.set_window_position(rect.x, rect.y);
        ui.set_window_size(rect.w, rect.h);
        state.frame = frame;
        state.last_frame_at = now;
        ui.request_repaint();
    } else if state.frame != frame {
        state.floating = None;
        let (x, y, w, h) = drawer_window_bounds(state.edge, display, frame);
        ui.set_window_position(x, y);
        ui.set_window_size(w, h);
        state.frame = frame;
        state.frame_since = now;
        state.last_frame_at = now;
        ui.request_repaint();
    }
    ui.set_click_through(frame == DrawerFrame::Idle && mode == DrawerMode::Smart);

    let active_circle = snap
        .circles
        .iter()
        .find(|c| c.circle_id == state.circle_id);
    let target_cid = active_circle.map_or_default(|c| c.circle_id.clone());
    let target_name = active_circle.map_or("暂无茶几", |c| c.name.as_str()).to_owned();

    // Handle native OS file/folder/text drops directly onto the floating drawer at the cursor spot.
    let drop_pos = (state.frame == DrawerFrame::Expanded && window_ready_for_expand)
        .then(|| state.board.pointer_to_drop_norm(ui.pointer()))
        .flatten();
    let dropped_files: Vec<String> = ui
        .dropped_files()
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let dropped = !dropped_files.is_empty() || ui.dropped_text().is_some();
    let valid_target = state.accepts_drop(ui.files_hovering() || ui.text_hovering(), dropped);
    if dropped && !valid_target {
        state.os_drag_active = false;
        state.last_drop_feedback = Some(("未分享，请重新选择茶几".to_owned(), now));
    } else if !dropped_files.is_empty() {
        let count = dropped_files.len();
        commands.push(UiCommand::PublishTableFiles {
            circle_id: target_cid.clone(),
            paths: dropped_files,
            note: None,
            drop_pos,
        });
        state.os_drag_active = false;
        state.begin_expand_transient(now);
        let msg = if count > 1 {
            format!("已将 {count} 个文件堆叠放到「{target_name}」茶几")
        } else {
            format!("已随手放到「{target_name}」茶几")
        };
        state.last_drop_feedback = Some((msg, now));
        if !state.pinned {
            state.drop_hold_until = Some(now + MIN_DROP_FEEDBACK);
        }
    } else if let Some(text) = ui.dropped_text() {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            commands.push(UiCommand::PublishTableText {
                circle_id: target_cid.clone(),
                text: trimmed.to_owned(),
                note: None,
                drop_pos,
            });
            state.os_drag_active = false;
            state.begin_expand_transient(now);
            state.last_drop_feedback = Some((format!("已把便签放到「{target_name}」茶几"), now));
            if !state.pinned {
                state.drop_hold_until = Some(now + MIN_DROP_FEEDBACK);
            }
        }
    }

    let pointer_inside = ui
        .pointer()
        .is_some_and(|(x, y)| (0.0..win_w).contains(&x) && (0.0..win_h).contains(&y));
    // A native drag can end without delivering a new local mouse move.
    // Recheck the actual pointer only when an automatic dismissal is due.
    let pointer_inside = if !pointer_inside
        && state.expanded
        && !state.pinned
        && window_ready_for_expand
        && state.auto_collapse_at.is_some_and(|at| at <= now)
        && state.drop_hold_until.is_none_or(|at| at <= now)
        && ui.window_position().is_some_and(|(left, top)| {
            drawer_pointer(ui)
                .is_some_and(|(x, y)| Rect::new(left, top, win_w, win_h).contains(x, y))
        }) {
        // Without a local hover, leaving may not generate a redraw either.
        ui.request_repaint_after(AUTO_COLLAPSE_AFTER_LEAVE);
        true
    } else {
        pointer_inside
    };
    let hovering_drop = hovering_files || ui.text_hovering();
    if let Some(delay) = state.evaluate_auto_collapse(now, pointer_inside, hovering_drop) {
        if delay.is_zero() {
            ui.request_repaint();
        } else {
            ui.request_repaint_after(delay);
        }
    }

    // Phase 1: Compact Edge Peek Pill
    if !state.expanded && state.anim_t <= 0.002 {
        render_collapsed_peek_handle(ui, snap, state);
        return;
    }

    // Phase 2: Smooth sliding/unfurling motion shell
    if state.anim_t < 0.96 || !window_ready_for_expand {
        let count = snap
            .shared_table_items
            .iter()
            .filter(|it| it.circle_id == target_cid)
            .count();
        render_sliding_drawer_frame(ui, state, count);
        return;
    }

    state.mark_read(&target_cid);
    // Phase 3: Fully expanded adaptive Coffee Table Drawer
    let theme = ui.theme();
    let mut board_feedback: Option<String> = None;
    let canvas_h = (win_h - 106.0).max(168.0);

    let mut panel = ui.column().w_fill().h_fill().p(4);
    if let Some(color) = state.top_drop_background() {
        panel = panel.bg(color);
    }
    panel.children(|ui| {
        ui.column()
            .w_fill()
            .h_fill()
            .p(12)
            .gap(8)
            .bg(theme.surface)
            .border(
                1,
                if hovering_files {
                    theme.accent
                } else {
                    theme.border_strong
                },
            )
            .rounded(16)
            .children(|ui| {
                // Compact header bar
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(6)
                    .children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::Coffee)
                                .size(16)
                                .text_color(brand_ink(&theme));
                            if snap.circles.len() > 1 {
                                let choices: Vec<_> = snap
                                    .circles
                                    .iter()
                                    .map(|c| {
                                        let name = if state.unread.contains(&c.circle_id) {
                                            format!("{} · 未读", c.name)
                                        } else {
                                            c.name.clone()
                                        };
                                        (c.circle_id.clone(), name)
                                    })
                                    .collect();
                                let mut selected = target_cid.clone();
                                if ui.select(&mut selected, &choices).small().w(132).changed() {
                                    state.circle_id = selected;
                                }
                            } else {
                                ui.text(&target_name).font_semibold().w(128).truncate();
                            }
                        });
                        ui.row().gap(4).items_center().children(|ui| {
                            if snap
                                .shared_table_items
                                .iter()
                                .any(|it| it.circle_id == target_cid)
                                && ui
                                    .button("整理")
                                    .icon(IconName::Layers)
                                    .icon_only()
                                    .ghost()
                                    .small()
                                    .tooltip("按网格整理当前茶几的卡片，成员同步可见")
                                    .clicked()
                            {
                                commands.push(UiCommand::ClearTableItemPositions {
                                    circle_id: target_cid.clone(),
                                });
                            }
                            let label = if state.pinned {
                                "取消固定"
                            } else {
                                "固定小窗"
                            };
                            let pin = ui
                                .button(label)
                                .icon(IconName::Pin)
                                .icon_only()
                                .small()
                                .tooltip(label);
                            let pin = if state.pinned {
                                pin.primary()
                            } else {
                                pin.ghost()
                            };
                            if pin.clicked() {
                                state.pinned = !state.pinned;
                                if state.pinned {
                                    state.auto_collapse_at = None;
                                }
                            }
                            if ui
                                .button("收起")
                                .icon(match state.edge {
                                    Edge::Left => IconName::ChevronLeft,
                                    Edge::Right => IconName::ChevronRight,
                                    _ => IconName::ChevronUp,
                                })
                                .icon_only()
                                .tooltip("收起小窗")
                                .ghost()
                                .small()
                                .clicked()
                            {
                                state.pinned = false;
                                state.auto_collapse_at = None;
                                state.expanded = false;
                                state.pointer_entered_expanded = false;
                                ui.request_repaint();
                            }
                            if ui
                                .button("完整")
                                .icon(IconName::WindowRestore)
                                .icon_only()
                                .tooltip("打开完整茶几")
                                .ghost()
                                .small()
                                .clicked()
                            {
                                *open_full_table = true;
                            }
                            if ui
                                .button("关闭")
                                .icon(IconName::Close)
                                .icon_only()
                                .ghost()
                                .small()
                                .tooltip("隐藏小窗（拖文件、按 ⌥⇧T 或从托盘可再次唤出）")
                                .clicked()
                            {
                                state.pinned = false;
                                state.expanded = false;
                                state.anim_t = 0.0;
                                state.auto_collapse_at = None;
                                *close_drawer = true;
                            }
                        });
                    });

                // Full-bleed photo & macOS-stack freeform tabletop
                let started_os_drag = render_coffee_table_canvas(
                    ui,
                    snap,
                    &target_cid,
                    canvas_h,
                    hovering_files,
                    Some(state.edge),
                    thumbs,
                    &mut state.board,
                    backend_tx,
                    commands,
                    &mut board_feedback,
                );
                if started_os_drag && !state.pinned {
                    state.pointer_entered_expanded = true;
                    state.auto_collapse_at = Some(now + Duration::from_millis(260));
                }

                if let Some(msg) = board_feedback {
                    state.last_drop_feedback = Some((msg, now));
                }

                // Minimal footer utility strip
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(6)
                    .children(|ui| {
                        let status_msg = if unbezel_platform::os_outbound_drag_active() {
                            "松开即可保存到目标位置"
                        } else if state.os_drag_active || hovering_files {
                            "松开文件即可分享到当前茶几"
                        } else if let Some((message, _)) = &state.last_drop_feedback {
                            message.as_str()
                        } else if unbezel_platform::SUPPORTS_FILE_DRAG
                            && snap.shared_table_items.iter().any(|item| {
                                item.circle_id == target_cid
                                    && !item.is_text
                                    && !item.is_local
                                    && (item.source_online || !item.local_paths.is_empty())
                            })
                        {
                            "点击下载，或拖到桌面和文件夹"
                        } else if state.pinned {
                            "已固定 · 拖入文件即可分享"
                        } else {
                            "移开鼠标自动收起"
                        };
                        ui.text(status_msg)
                            .text_sm()
                            .text_color(if state.last_drop_feedback.is_some() {
                                brand_ink(&theme)
                            } else {
                                theme.muted_foreground
                            })
                            .truncate()
                            .w(Sizing::FILL);

                        if active_circle.is_some() && ui.button("放文件").primary().small().clicked() {
                            state.pinned = true;
                            state.auto_collapse_at = None;
                            commands.push(UiCommand::PickTableFiles {
                                circle_id: target_cid.clone(),
                                note: None,
                                pick_folder: false,
                            });
                        }
                    });
            });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawer_does_not_publish_to_a_replacement_table() {
        let mut drawer = TableDrawerState::default();
        assert!(!drawer.accepts_drop(false, true));
        drawer.circle_id = "family".into();
        assert!(drawer.accepts_drop(true, false));
        drawer.circle_id = "work".into();
        assert!(!drawer.accepts_drop(true, false));
        assert!(!drawer.accepts_drop(false, true));
        assert!(drawer.accepts_drop(false, true));
    }

    #[test]
    fn pending_drag_survives_stale_snapshots_but_yields_to_the_saved_position() {
        let mut board = CoffeeTableBoardState::default();
        let mut snap = AppSnapshot::default();
        snap.shared_table_items.push(SharedTableItemInfo {
            source: "device".into(),
            id: 3,
            ..Default::default()
        });
        board.stage_position(&snap.shared_table_items[0], [0.1, 0.7]);
        board.sync_positions(&snap);
        assert_eq!(board.optimistic_positions.len(), 1);
        snap.table_item_positions
            .insert("device:3".into(), [0.5, 0.5]);
        board.sync_positions(&snap);
        assert_eq!(board.optimistic_positions.len(), 1);
        snap.table_item_positions
            .insert("device:3".into(), [0.1, 0.7]);
        board.sync_positions(&snap);
        assert!(board.optimistic_positions.is_empty());
        board.stage_position(&snap.shared_table_items[0], [0.6, 0.3]);
        snap.shared_table_items[0].revision += 1;
        board.sync_positions(&snap);
        assert!(board.optimistic_positions.is_empty());
    }

    #[test]
    fn removing_a_card_preserves_slots_and_free_positions_even_when_scroll_height_changes() {
        let first = SharedTableItemInfo {
            slot: Some(0),
            ..Default::default()
        };
        let last = SharedTableItemInfo {
            slot: Some(7),
            id: 7,
            ..Default::default()
        };
        let board = CoffeeTableBoardState::default();
        let snap = AppSnapshot::default();
        let size = (FILE_CARD_W, FILE_CARD_H);
        for width in [404.0, 648.0, 922.0] {
            let (before, _) = stable_grid(width, &[&first, &last], &[size, size], &snap, &board);
            let (after, h) = stable_grid(width, &[&last], &[size], &snap, &board);
            assert_eq!(before[1], after[0]);
            assert!(after[0].y + after[0].h <= h);
            let (x, y) = px_to_norm(94.0, 152.0, size.0, size.1, width, 910.0);
            let updated = norm_to_card_rect(x, y, size.0, size.1, width, 315.0);
            assert!((updated.y - 152.0).abs() < 0.01);
        }
    }

    #[test]
    fn tile_grid_keeps_all_rows_inside_scroll_extent() {
        let sizes = [
            (FILE_CARD_W, FILE_CARD_H),
            (PHOTO_MAX_W, 88.0),
            (90.0, PHOTO_MAX_H),
        ]
        .repeat(9);
        for width in [344.0, 412.0, 630.0, 917.0] {
            let (grid, height) = tile_grid(width, &sizes);
            assert_eq!(grid.len(), sizes.len());
            for (i, a) in grid.iter().enumerate() {
                assert!(a.x >= 0.0 && a.x + a.w <= width && a.y + a.h <= height);
                for b in &grid[..i] {
                    assert!(
                        a.x >= b.x + b.w
                            || b.x >= a.x + a.w
                            || a.y >= b.y + b.h
                            || b.y >= a.y + a.h
                    );
                }
            }
        }
    }

    #[test]
    fn drawer_edge_parsing_and_labels_roundtrip() {
        assert_eq!(parse_drawer_edge("top"), Some(Edge::Top));
        assert_eq!(parse_drawer_edge("RIGHT"), Some(Edge::Right));
        assert_eq!(parse_drawer_edge("left"), Some(Edge::Left));
        assert_eq!(parse_drawer_edge("off"), None);
        assert_eq!(parse_drawer_edge("none"), None);
        assert_eq!(parse_drawer_edge("unknown"), Some(Edge::Top));

        assert_eq!(drawer_edge_to_str(Some(Edge::Top)), "top");
        assert_eq!(drawer_edge_to_str(Some(Edge::Right)), "right");
        assert_eq!(drawer_edge_to_str(Some(Edge::Left)), "left");
        assert_eq!(drawer_edge_to_str(None), "off");

        assert_eq!(drawer_edge_label("top"), "顶部居中");
        assert_eq!(drawer_edge_label("right"), "右侧边缘");
        assert_eq!(drawer_edge_label("left"), "左侧边缘");
        assert_eq!(drawer_edge_label("off"), "关闭自动弹出");
    }

    #[test]
    fn compact_pill_never_stretches_in_expanded_window() {
        let top_pill = compact_pill_rect(Edge::Top, 680.0, 408.0);
        assert_eq!(top_pill.w, 166.0);
        assert_eq!(top_pill.h, 32.0);
        assert!((top_pill.x - 257.0).abs() < 1.0);

        let right_pill = compact_pill_rect(Edge::Right, 452.0, 556.0);
        assert_eq!(right_pill.w, 38.0);
        assert_eq!(right_pill.h, 146.0);
    }

    #[test]
    fn photo_tile_preserves_natural_portrait_and_landscape_aspect() {
        let portrait = Bitmap::from_rgba(90, 160, vec![255; 90 * 160 * 4]).unwrap();
        let (pw, ph) = tile_visual_size(Some(&portrait));
        assert!(ph > pw * 1.4, "portrait should stay tall: {pw}x{ph}");

        let landscape = Bitmap::from_rgba(160, 90, vec![255; 160 * 90 * 4]).unwrap();
        let (lw, lh) = tile_visual_size(Some(&landscape));
        assert!(lw > lh * 1.4, "landscape should stay wide: {lw}x{lh}");
    }

    #[test]
    fn hover_expanded_drawer_auto_collapses_when_mouse_leaves() {
        let t0 = Instant::now();
        let mut st = TableDrawerState::default();
        st.begin_expand_transient(t0);
        assert!(st.expanded);
        assert!(!st.pinned);

        assert_eq!(
            st.evaluate_auto_collapse(t0 + Duration::from_millis(50), true, false),
            None
        );
        assert!(st.pointer_entered_expanded);
        assert!(st.auto_collapse_at.is_none());

        let delay = st.evaluate_auto_collapse(t0 + Duration::from_millis(100), false, false);
        assert!(delay.is_some());
        assert!(st.expanded);

        let fire = st.evaluate_auto_collapse(
            t0 + Duration::from_millis(100) + AUTO_COLLAPSE_AFTER_LEAVE + Duration::from_millis(10),
            false,
            false,
        );
        assert_eq!(fire, Some(Duration::ZERO));
        assert!(!st.expanded);
    }

    #[test]
    fn drag_only_expands_near_target_and_preserves_pinning() {
        let mut st = TableDrawerState::default();
        assert!(st.on_drag_signal(true, Edge::Right, None));
        assert_eq!(st.target_frame(DrawerMode::Smart), DrawerFrame::Drag);
        assert!(!st.expanded);
        st.approach(true);
        assert!(st.expanded);
        assert!(!st.on_drag_signal(false, Edge::Right, None));
        assert!(st.auto_collapse_at.is_some());
        st.open_expanded_pinned(Edge::Top, "home");
        st.on_drag_signal(true, Edge::Top, None);
        st.on_drag_signal(false, Edge::Top, None);
        assert!(st.pinned && st.expanded);
        assert!(st.auto_collapse_at.is_none());
    }

    #[test]
    fn hover_requires_two_stages_and_cancels_on_exit() {
        let mut st = TableDrawerState::default();
        let now = Instant::now();
        for mode in [DrawerMode::Smart, DrawerMode::Minimal] {
            st.reset_window();
            assert_eq!(st.update_hover(now, true, mode), Some(PEEK_HOVER_DWELL));
            st.update_hover(now + Duration::from_millis(250), false, mode);
            assert_eq!(st.target_frame(mode), DrawerFrame::Idle);
            let start = now + Duration::from_secs(1);
            st.update_hover(start, true, mode);
            st.update_hover(start + PEEK_HOVER_DWELL, true, mode);
            assert_eq!(st.target_frame(mode), DrawerFrame::Peek);
            st.update_hover(start + OPEN_HOVER_DWELL, true, mode);
            assert!(st.expanded && !st.pinned);
        }
        st.reset_window();
        assert_eq!(st.target_frame(DrawerMode::Always), DrawerFrame::Always);
        assert_eq!(st.update_hover(now, true, DrawerMode::Off), None);
    }

    #[test]
    fn notification_expires_without_changing_circle_or_opening_drawer() {
        let mut st = TableDrawerState {
            circle_id: "home".into(),
            ..Default::default()
        };
        st.on_remote_peek("team", "新文件");
        assert_eq!(st.target_frame(DrawerMode::Smart), DrawerFrame::Notice);
        let until = st.notice.as_ref().unwrap().2;
        st.update_hover(until, false, DrawerMode::Smart);
        assert_eq!(st.target_frame(DrawerMode::Smart), DrawerFrame::Idle);
        assert_eq!(st.circle_id, "home");
        st.mark_read("home");
        assert!(st.unread.contains("team"));
        st.mark_read("team");
        assert!(st.unread.is_empty());
        st.open_expanded_pinned(Edge::Top, "home");
        st.on_remote_peek("team", "新便签");
        assert_eq!(st.circle_id, "home");
        assert!(st.pinned && st.notice.is_none());
    }

    #[test]
    fn drop_feedback_waits_for_leave_and_reentry_cancels_the_countdown() {
        let now = Instant::now();
        let mut st = TableDrawerState::default();
        st.begin_expand_transient(now);
        let end = now + MIN_DROP_FEEDBACK;
        st.drop_hold_until = Some(end);
        assert_eq!(st.evaluate_auto_collapse(now, true, false), None);
        assert_eq!(
            st.evaluate_auto_collapse(now, false, false),
            Some(MIN_DROP_FEEDBACK)
        );
        assert_eq!(st.evaluate_auto_collapse(end, true, false), None);
        assert!(st.expanded && st.auto_collapse_at.is_none());

        let leave = end + Duration::from_secs(10);
        assert_eq!(
            st.evaluate_auto_collapse(leave, false, false),
            Some(AUTO_COLLAPSE_AFTER_LEAVE)
        );
        let return_at = leave + AUTO_COLLAPSE_AFTER_LEAVE;
        assert_eq!(st.evaluate_auto_collapse(return_at, true, false), None);
        assert!(st.expanded && st.auto_collapse_at.is_none());
        let second_leave = return_at + Duration::from_secs(1);
        assert_eq!(
            st.evaluate_auto_collapse(second_leave, false, false),
            Some(AUTO_COLLAPSE_AFTER_LEAVE)
        );
        assert_eq!(
            st.evaluate_auto_collapse(second_leave + AUTO_COLLAPSE_AFTER_LEAVE, false, false),
            Some(Duration::ZERO)
        );
        assert!(!st.expanded);
    }

    #[test]
    fn drop_feedback_does_not_close_during_a_second_drag() {
        let now = Instant::now();
        let mut st = TableDrawerState::default();
        st.begin_expand_transient(now);
        st.auto_collapse_at = Some(now);
        assert_eq!(st.evaluate_auto_collapse(now, false, true), None);
        st.board.dragging_key = Some("item".into());
        st.auto_collapse_at = Some(now);
        assert_eq!(st.evaluate_auto_collapse(now, false, false), None);
        assert!(st.expanded && st.auto_collapse_at.is_none());
    }

    #[test]
    fn compact_frames_share_the_same_anchor_and_hidden_window_passes_clicks() {
        let mut st = TableDrawerState::default();
        let opts = drawer_window_options(Edge::Top, None, &mut st, DrawerMode::Smart);
        assert!(opts.click_through);
        assert_eq!(opts.size, (58.0, 10.0));
        for frame in [
            DrawerFrame::Idle,
            DrawerFrame::Peek,
            DrawerFrame::Notice,
            DrawerFrame::Drag,
            DrawerFrame::Expanded,
        ] {
            let (x, _, w, _) = drawer_window_bounds(Edge::Top, None, frame);
            assert!((x + w / 2.0 - 720.0).abs() < 0.01);
            let (_, y, _, h) = drawer_window_bounds(Edge::Right, None, frame);
            assert!((y + h / 2.0 - 450.0).abs() < 0.01);
        }
        assert!(AppSnapshot::default().automatic_drawer_edge().is_none());
    }

    #[derive(Default)]
    struct DrawerTest {
        drawer: TableDrawerState,
        snap: AppSnapshot,
        thumbs: HashMap<String, Vec<Bitmap>>,
        close: bool,
        commands: Vec<UiCommand>,
    }

    impl cpui::App for DrawerTest {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            render_table_drawer(
                ui,
                &self.snap,
                &self.thumbs,
                &mut self.drawer,
                &tokio::sync::mpsc::unbounded_channel().0,
                &mut self.commands,
                &mut false,
                &mut self.close,
            );
        }
    }

    fn drawer_test_app() -> DrawerTest {
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, Platform};

        let mut app = DrawerTest::default();
        app.snap.local_device = Some(DeviceInfo::new(
            DeviceId::new("local"),
            "Desktop",
            Platform::MacOs,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1440, 900, 14.0, 1.0),
            DeviceCapabilities::desktop_full(),
        ));
        assert!(app.snap.automatic_drawer_edge().is_none());
        for id in ["home", "team"] {
            app.snap.circles.push(crate::state::CircleInfo {
                circle_id: id.into(),
                name: id.into(),
                ..Default::default()
            });
        }
        assert_eq!(app.snap.automatic_drawer_edge(), Some(Edge::Top));
        app
    }

    #[test]
    fn scrollable_drawer_defers_take_until_release_even_on_the_action_label() {
        let mut app = drawer_test_app();
        app.drawer.open_expanded_pinned(Edge::Top, "home");
        app.drawer.anim_t = 1.0;
        for id in 0..13 {
            app.snap.shared_table_items.push(SharedTableItemInfo {
                id,
                slot: Some(id as u32),
                circle_id: "home".into(),
                source: "peer".into(),
                files: vec![format!("{id}.pdf")],
                source_online: true,
                ..Default::default()
            });
        }
        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let (_, _, w, h) = drawer_window_bounds(Edge::Top, None, DrawerFrame::Expanded);
        let mut surface = cpui::Offscreen::new(w, h, 1.0).unwrap();
        for _ in 0..5 {
            ctx.frame(&mut surface, &mut app);
        }
        let board = &app.drawer.board;
        let viewport = board.scroll_viewport.unwrap();
        assert!(viewport.h > 0.0 && viewport.h < board.last_canvas_rect.h);
        let x = board.last_canvas_rect.x
            + BOARD_PAD_X
            + (PHOTO_MAX_W - FILE_CARD_W) * 0.5
            + FILE_CARD_W
            - 22.0;
        let y = board.last_canvas_rect.y + BOARD_PAD_Y + FILE_CARD_H - 16.0;
        for down in [false, true, false] {
            ctx.input.pointer = Some((x, y));
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
            if down {
                assert!(app.drawer.board.is_dragging());
                assert!(app.commands.is_empty());
            }
        }
        assert!(matches!(
            &app.commands[..],
            [UiCommand::TakeTableItem { payload_id: 0, .. }]
        ));
    }

    #[test]
    fn photo_frame_stays_inside_hit_bounds_and_blocks_underlying_card() {
        // Aspect ratio must remain exact inside the Polaroid mat (16:9 bitmap inside 176x99 card).
        let wide_bmp = Bitmap::from_rgba(160, 90, vec![220; 160 * 90 * 4]).unwrap();
        let card = Rect::new(20.0, 30.0, 176.0, 99.0);
        let img = photo_image_rect(card, &wide_bmp);
        assert!(img.x > card.x && img.y > card.y);
        assert!(img.x + img.w < card.x + card.w && img.y + img.h < card.y + card.h);
        assert!(
            ((img.w / img.h) - (160.0 / 90.0)).abs() < 0.01,
            "photo aspect distorted: {img:?}"
        );

        let mut app = drawer_test_app();
        app.drawer.open_expanded_pinned(Edge::Top, "home");
        app.drawer.anim_t = 1.0;
        let bg_item = SharedTableItemInfo {
            id: 10,
            circle_id: "home".into(),
            source: "peer".into(),
            files: vec!["underneath.pdf".into()],
            source_online: true,
            ..Default::default()
        };
        let fg_photo = SharedTableItemInfo {
            id: 20,
            circle_id: "home".into(),
            source: "peer".into(),
            files: vec!["cover.png".into()],
            source_online: true,
            ..Default::default()
        };
        let bg_key = item_storage_key(&bg_item);
        let photo_key = item_storage_key(&fg_photo);
        app.snap.table_item_positions.insert(bg_key, [0.2, 0.16]);
        app.snap
            .table_item_positions
            .insert(photo_key.clone(), [0.24, 0.24]);
        let bmp = Bitmap::from_rgba(120, 90, vec![220; 120 * 90 * 4]).unwrap();
        app.thumbs.insert(photo_key.clone(), vec![bmp]);
        app.snap.shared_table_items.push(bg_item);
        app.snap.shared_table_items.push(fg_photo);

        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let (_, _, w, h) = drawer_window_bounds(Edge::Top, None, DrawerFrame::Expanded);
        let mut surface = cpui::Offscreen::new(w, h, 1.0).unwrap();
        for _ in 0..2 {
            ctx.frame(&mut surface, &mut app);
        }
        let canvas = app.drawer.board.last_canvas_rect;
        let (pw, ph) = tile_visual_size(app.thumbs.values().next().and_then(|v| v.first()));
        let fg_base = norm_to_card_rect(0.24, 0.24, pw, ph, canvas.w, canvas.h);
        // Click 6px ABOVE `fg_base.y` — strictly outside base rect, inside painted landing frame
        // (pinning `first_seen` at `now` per frame so debug-build frame time doesn't finish landing).
        let click_pt = (canvas.x + fg_base.x + 8.0, canvas.y + fg_base.y - 6.0);
        for down in [false, true, false] {
            app.drawer
                .board
                .first_seen
                .insert(photo_key.clone(), Instant::now());
            ctx.input.pointer = Some(click_pt);
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
        }
        assert!(
            matches!(
                &app.commands[..],
                [UiCommand::TakeTableItem { payload_id: 20, .. }]
            ),
            "clicking painted landing photo frame above base rect must hit foreground photo, got {:?}",
            app.commands
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn high_dpi_drawer_has_the_same_logical_size_and_center() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let screen = DisplaySpec::from_diagonal_inches(
                (1440.0 * scale) as u32, (900.0 * scale) as u32, 14.0, scale,
            );
            for edge in [Edge::Top, Edge::Left, Edge::Right] {
                let actual = docked_bounds(edge, Some(screen), DrawerFrame::Expanded);
                let expected = docked_bounds(edge, None, DrawerFrame::Expanded);
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn floating_placement_uses_the_pointer_monitor_and_stays_inside_its_work_area() {
        let area = Rect::new(-1440.0, 28.0, 1440.0, 850.0);
        let center = floating_bounds((-800.0, 400.0), area);
        assert!((center.x + center.w * 0.5 + 800.0).abs() < 0.01);
        assert!((center.y + center.h * 0.5 - 400.0).abs() < 0.01);
        for point in [(-1440.0, 0.0), (-1.0, 899.0)] {
            let r = floating_bounds(point, area);
            assert!(r.x >= area.x && r.y >= area.y);
            assert!(r.x + r.w <= area.x + area.w && r.y + r.h <= area.y + area.h);
        }
    }

    #[test]
    fn top_file_drag_expands_in_one_event_from_a_hidden_handle() {
        let mut app = drawer_test_app();
        let placement = DrawerPlacement::Top { monitor: 0, fraction: 0.5 };
        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let mut surface = cpui::Offscreen::new(58.0, 10.0, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);
        assert!(app.drawer.on_drag_signal(true, Edge::Top, Some(placement)));
        assert!(app.drawer.expanded && app.drawer.os_drag_active);
        let output = ctx.frame(&mut surface, &mut app);
        assert_eq!(output.window_size, Some((680.0, 408.0)));
        assert_eq!(output.window_position, Some((380.0, 0.0)));
        assert_eq!(output.click_through, Some(false));

        // No further move, hover or shake events after reaching top center.
        let mut surface = cpui::Offscreen::new(680.0, 408.0, 1.0).unwrap();
        for _ in 0..8 {
            app.drawer.last_frame_at = Instant::now()
                .checked_sub(Duration::from_millis(50))
                .unwrap();
            ctx.frame(&mut surface, &mut app);
        }
        assert_eq!(app.drawer.anim_t, 1.0);
        assert!(app.drawer.expanded && app.drawer.auto_collapse_at.is_none());
        assert!(app.commands.is_empty());
        app.drawer.on_drag_signal(false, Edge::Top, None);
        assert!(app.drawer.auto_collapse_at.is_some());
        ctx.input.pointer = Some((340.0, 0.0));
        ctx.input.dropped.push("top.pdf".into());
        ctx.frame(&mut surface, &mut app);
        ctx.frame(&mut surface, &mut app);
        assert!(matches!(app.commands.as_slice(),
            [UiCommand::PublishTableFiles { circle_id, paths, .. }]
            if circle_id == "home" && paths == &["top.pdf"]));
    }

    #[test]
    fn top_drag_lands_on_the_selected_screen_away_from_its_taskbar() {
        let area = Rect::new(-1920.0, -100.0, 1920.0, 1000.0);
        for fraction in [0.0, 0.03, 0.5, 0.95, 0.999] {
            let rect = top_drop_bounds(area, fraction);
            assert!(rect.x >= area.x && rect.x + rect.w <= area.x + area.w);
            assert!(rect.contains(area.x + area.w * fraction, area.y + 1.0));
        }
    }

    #[test]
    fn floating_drag_stays_put_publishes_once_and_returns_to_the_dock() {
        let mut app = drawer_test_app();
        app.drawer.circle_id = "team".into();
        app.drawer.on_drag_signal(true, Edge::Right, None);
        app.drawer.summon(DrawerPlacement::Pointer((700.0, 400.0)));
        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let mut surface = cpui::Offscreen::new(500.0, 332.0, 1.0).unwrap();
        let opened = ctx.frame(&mut surface, &mut app);
        assert_eq!(opened.window_position, Some((450.0, 234.0)));
        assert_eq!(opened.window_size, Some((500.0, 332.0)));
        app.drawer.anim_t = 1.0;
        ctx.input.file_hover = true;
        ctx.input.pointer = Some((310.0, 165.0));
        let moved = ctx.frame(&mut surface, &mut app);
        assert!(moved.window_position.is_none());
        assert!(app.commands.is_empty());

        app.drawer.on_drag_signal(false, Edge::Right, None);
        ctx.input.file_hover = false;
        ctx.input.dropped.push("sample.pdf".into());
        ctx.frame(&mut surface, &mut app);
        ctx.frame(&mut surface, &mut app);
        assert!(matches!(app.commands.as_slice(),
            [UiCommand::PublishTableFiles { circle_id, paths, .. }]
            if circle_id == "team" && paths == &["sample.pdf"]));
        app.drawer.drop_hold_until = Some(Instant::now());
        app.drawer.auto_collapse_at = Some(Instant::now());
        ctx.frame(&mut surface, &mut app);
        assert!(app.drawer.expanded && app.drawer.auto_collapse_at.is_none());
        ctx.input.pointer = Some((501.0, 150.0));
        ctx.frame(&mut surface, &mut app);
        assert!(app.drawer.expanded && app.drawer.auto_collapse_at.is_some());
        ctx.input.pointer = Some((10.0, 10.0));
        ctx.frame(&mut surface, &mut app);
        assert!(app.drawer.expanded && app.drawer.auto_collapse_at.is_none());
        ctx.input.pointer = None;
        app.drawer.auto_collapse_at = Some(Instant::now());
        ctx.frame(&mut surface, &mut app);
        assert!(!app.drawer.expanded);
        app.drawer.anim_t = 0.0;
        let collapsed = ctx.frame(&mut surface, &mut app);
        let display = app.snap.local_device.as_ref().map(|d| d.display);
        let (x, y, _, _) = drawer_window_bounds(Edge::Right, display, DrawerFrame::Idle);
        assert_eq!(collapsed.window_position, Some((x, y)));
        assert!(app.drawer.floating.is_none());
    }

    #[test]
    fn cancelled_drag_waits_for_mouse_leave_and_pinned_drawer_does_not_move() {
        let mut st = TableDrawerState::default();
        st.summon(DrawerPlacement::Pointer((450.0, 300.0)));
        assert!(!st.expanded);
        st.on_drag_signal(true, Edge::Top, None);
        st.summon(DrawerPlacement::Pointer((450.0, 300.0)));
        assert!(st.expanded);
        st.on_drag_signal(false, Edge::Top, None);
        let now = Instant::now() + AUTO_COLLAPSE_AFTER_MOUSE_UP;
        st.evaluate_auto_collapse(now, true, false);
        assert!(st.expanded && st.auto_collapse_at.is_none());
        st.evaluate_auto_collapse(now, false, false);
        st.evaluate_auto_collapse(now + AUTO_COLLAPSE_AFTER_LEAVE, false, false);
        assert!(!st.expanded);
        st.reset_window();
        st.open_expanded_pinned(Edge::Left, "home");
        st.on_drag_signal(true, Edge::Left, None);
        st.summon(DrawerPlacement::Pointer((800.0, 600.0)));
        assert!(st.pinned && st.floating.is_none());
    }

    #[test]
    fn notice_click_opens_its_circle_and_manual_mode_closes_without_a_handle() {
        let mut app = drawer_test_app();
        app.drawer.on_remote_peek("team", "新文件");
        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let mut surface = cpui::Offscreen::new(244.0, 38.0, 1.0).unwrap();
        for _ in 0..3 {
            ctx.frame(&mut surface, &mut app);
        }
        assert_eq!(app.drawer.circle_id, "home");
        for down in [false, true, false] {
            ctx.input.pointer = Some((100.0, 18.0));
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
        }
        assert!(app.drawer.expanded);
        assert_eq!(app.drawer.circle_id, "team");
        app.snap.table_drawer_mode = DrawerMode::Off;
        app.drawer.open_expanded_pinned(Edge::Top, "home");
        ctx.frame(&mut surface, &mut app);
        assert!(!app.close);
        app.drawer.pinned = false;
        app.drawer.expanded = false;
        app.drawer.anim_t = 0.0;
        ctx.frame(&mut surface, &mut app);
        assert!(app.close);
    }

    #[test]
    fn tile_visual_classifier_covers_common_file_types() {
        let img = SharedTableItemInfo {
            files: vec!["vacation.HEIC".to_owned()],
            ..SharedTableItemInfo::default()
        };
        assert_eq!(classify_item_visual(&img).0, TileVisualKind::Image);

        let pdf = SharedTableItemInfo {
            files: vec!["invoice.pdf".to_owned()],
            ..SharedTableItemInfo::default()
        };
        assert_eq!(classify_item_visual(&pdf).0, TileVisualKind::Pdf);

        let folder = SharedTableItemInfo {
            files: vec!["trip/a.jpg".to_owned(), "trip/b.jpg".to_owned()],
            ..SharedTableItemInfo::default()
        };
        assert_eq!(classify_item_visual(&folder).0, TileVisualKind::Folder);

        let note = SharedTableItemInfo {
            is_text: true,
            text: "取件码 8842".to_owned(),
            ..SharedTableItemInfo::default()
        };
        assert_eq!(classify_item_visual(&note).0, TileVisualKind::Note);
        let link = SharedTableItemInfo {
            preview: "https://example.com/".into(),
            ..note
        };
        assert_eq!(classify_item_visual(&link).0, TileVisualKind::Link);
    }

    #[test]
    fn outbound_drag_triggers_on_edge_exit_but_not_tabletop_rearrange() {
        let rect = Rect::new(0.0, 0.0, 620.0, 200.0);
        // Rearranging inside the tabletop must NOT hijack into an OS drag.
        assert!(!should_start_outbound_drag(
            Some((240.0, 120.0)),
            (180.0, 90.0),
            rect,
            Some(Edge::Top),
            true,
        ));
        // Pulling deliberately down to the bottom exit lip of a top drawer DOES hand off.
        assert!(should_start_outbound_drag(
            Some((240.0, 194.0)),
            (240.0, 110.0),
            rect,
            Some(Edge::Top),
            true,
        ));
        // Crossing outside the canvas or leaving the window completely DOES hand off.
        assert!(should_start_outbound_drag(
            Some((240.0, 210.0)),
            (240.0, 195.0),
            rect,
            None,
            true,
        ));
        assert!(should_start_outbound_drag(
            None,
            (240.0, 110.0),
            rect,
            Some(Edge::Top),
            true,
        ));
        // Stationary press (not moved yet) never triggers drag-out.
        assert!(!should_start_outbound_drag(
            None,
            (240.0, 194.0),
            rect,
            Some(Edge::Top),
            false,
        ));
    }
}
