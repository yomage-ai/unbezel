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
    Bitmap, BoxShadow, Color, ColorStop, CursorIcon, FillRule, Font, GradientShape, IconName,
    LineCap, Options, Painter, Path, Rect, Sizing, StrokeStyle, Style, Theme, Ui, Window,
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

// Full-bleed main Shared Coffee Table (C-scheme) artifact dimensions & floating chrome insets.
const FULL_PAD_X: f32 = 36.0;
const FULL_PAD_TOP: f32 = 72.0;
const FULL_PAD_BOT: f32 = 84.0;
const FULL_PHOTO_TAPE_TOP: f32 = 10.0;
const FULL_PHOTO_MAT_SIDE: f32 = 10.0;
const FULL_PHOTO_CAPTION_H: f32 = 38.0;
const FULL_PHOTO_IMG_MAX_W: f32 = 246.0;
const FULL_PHOTO_IMG_MAX_H: f32 = 176.0;
const FULL_PHOTO_PORTRAIT_H: f32 = 204.0;
const FULL_NOTE_W: f32 = 208.0;
const FULL_NOTE_H: f32 = 184.0;
const FULL_BOOK_W: f32 = 192.0;
const FULL_BOOK_H: f32 = 238.0;
const FULL_CASSETTE_W: f32 = 248.0;
const FULL_CASSETTE_H: f32 = 156.0;
const FULL_FILE_W: f32 = 204.0;
const FULL_FILE_H: f32 = 138.0;

pub(crate) const DIALOG_WITHDRAW_ITEM: &str = "withdraw_table_item";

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

#[derive(Debug, Clone)]
struct PendingWithdrawal {
    key: String,
    circle_id: String,
    from: String,
    payload_id: u64,
    title: String,
}

/// Interactive drag, optimistic placement & landing animation state for a spatial Coffee Table.
#[derive(Debug, Default)]
pub(crate) struct CoffeeTableBoardState {
    dragging_key: Option<String>,
    remove_press_key: Option<String>,
    pending_withdrawal: Option<PendingWithdrawal>,
    hovered_key: Option<String>,
    menu_key: Option<String>,
    pub(crate) context_menu_open: bool,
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
    last_full_table: bool,
    scroll_viewport: Option<Rect>,
    overlay_rects: Vec<Rect>,
}

impl CoffeeTableBoardState {
    pub(crate) fn begin_overlays(&mut self) {
        self.overlay_rects.clear();
    }

    pub(crate) fn block_overlay(&mut self, rect: Rect) {
        if rect.w > 0.0 && rect.h > 0.0 {
            self.overlay_rects.push(rect);
        }
    }

    fn overlay_blocks(&self, pointer_abs: Option<(f32, f32)>) -> bool {
        let Some((px, py)) = pointer_abs else {
            return false;
        };
        self.overlay_rects.iter().any(|r| point_in_rect(px, py, *r))
    }
    #[cfg(test)]
    pub(crate) fn overlay_rects_for_test(&self) -> &[Rect] {
        &self.overlay_rects
    }

    /// Converts an in-viewport window pointer coordinate into a normalized tabletop drop coordinate.
    pub(crate) fn pointer_to_drop_norm(&self, pointer_abs: Option<(f32, f32)>) -> Option<[f32; 2]> {
        let (px, py) = pointer_abs?;
        if let Some(vp) = self.scroll_viewport
            && !point_in_rect(px, py, vp)
        {
            return None;
        }
        let r = self.last_canvas_rect;
        let (pad_x, pad_top, pad_bot) = board_padding(self.last_full_table);
        let (card_w, card_h) = if self.last_full_table {
            (FULL_FILE_W, FULL_FILE_H)
        } else {
            (FILE_CARD_W, FILE_CARD_H)
        };
        if r.w <= card_w + pad_x * 2.0 || r.h <= card_h + pad_top + pad_bot {
            return None;
        }
        let lx = px - r.x;
        let ly = py - r.y;
        if lx < 0.0 || ly < 0.0 || lx > r.w || ly > r.h {
            return None;
        }
        let usable_w = (r.w - card_w - pad_x * 2.0).max(1.0);
        let usable_h = (r.h - card_h - pad_top - pad_bot).max(1.0);
        let nx = ((lx - pad_x - card_w * 0.5) / usable_w).clamp(0.0, 1.0);
        let ny = (ly - pad_top - card_h * 0.5).clamp(0.0, usable_h) / POSITION_UNIT;
        Some([nx, ny])
    }

    /// Resolves the final normalized drop coordinate shared by both hover preview and commit,
    /// falling back to the visible viewport center when the pointer is outside or absent.
    pub(crate) fn resolved_drop_norm(&self, pointer_abs: Option<(f32, f32)>) -> Option<[f32; 2]> {
        if let Some(pos) = self.pointer_to_drop_norm(pointer_abs) {
            return Some(pos);
        }
        let vp = self.scroll_viewport.unwrap_or(self.last_canvas_rect);
        if vp.w <= 1.0 || vp.h <= 1.0 {
            return None;
        }
        let cx = vp.x + vp.w * 0.5;
        let cy = vp.y + vp.h * 0.5;
        self.pointer_to_drop_norm(Some((cx, cy)))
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum DrawerDragSession {
    Target(String),
    Blocked,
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
    drag_session: Option<DrawerDragSession>,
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
    circle_menu_open: bool,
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
            drag_session: None,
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
            circle_menu_open: false,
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

    // Latch the target circle (or blocked state) for the entire drag session so that an
    // expiring circle or closing popup mid-drag can never silently retarget onto another table.
    fn accepts_drop(&mut self, hovering: bool, dropped: bool, overlay_blocked: bool) -> bool {
        if !hovering && !dropped {
            self.drag_session = None;
            return false;
        }
        if self.drag_session.is_none() {
            self.drag_session = Some(if overlay_blocked || self.circle_id.is_empty() {
                DrawerDragSession::Blocked
            } else {
                DrawerDragSession::Target(self.circle_id.clone())
            });
        } else if overlay_blocked {
            self.drag_session = Some(DrawerDragSession::Blocked);
        }
        let valid = !overlay_blocked
            && !self.circle_id.is_empty()
            && matches!(
                &self.drag_session,
                Some(DrawerDragSession::Target(id)) if id == &self.circle_id
            );
        if !valid && hovering && !dropped {
            self.drag_session = Some(DrawerDragSession::Blocked);
        }
        if !hovering || dropped {
            self.drag_session = None;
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
        let raw = if item.preview.trim().is_empty() {
            item.text.trim()
        } else {
            item.preview.trim()
        };
        if raw.starts_with("https://") || raw.starts_with("http://") {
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
        let preview = item.preview.trim();
        return if preview.is_empty() {
            item.text.trim().to_owned()
        } else {
            preview.to_owned()
        };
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

fn tile_visual_size_for(
    item: &SharedTableItemInfo,
    hero_thumb: Option<&Bitmap>,
    full_table: bool,
) -> (f32, f32) {
    if !full_table {
        return tile_visual_size(hero_thumb);
    }
    if let Some(bmp) = hero_thumb {
        let (bw, bh) = bmp.size();
        if bw > 0 && bh > 0 {
            let ratio = (bw as f32 / bh as f32).clamp(0.55, 2.0);
            let (img_w, img_h) = if ratio >= 1.0 {
                let w = FULL_PHOTO_IMG_MAX_W;
                let h = w / ratio;
                if h > FULL_PHOTO_IMG_MAX_H {
                    (FULL_PHOTO_IMG_MAX_H * ratio, FULL_PHOTO_IMG_MAX_H)
                } else {
                    (w, h)
                }
            } else {
                let h = FULL_PHOTO_PORTRAIT_H;
                let w = h * ratio;
                if w > FULL_PHOTO_IMG_MAX_W {
                    (FULL_PHOTO_IMG_MAX_W, FULL_PHOTO_IMG_MAX_W / ratio)
                } else {
                    (w, h)
                }
            };
            let tape_top = if item.files.len() <= 1 {
                FULL_PHOTO_TAPE_TOP
            } else {
                0.0
            };
            let total_w = (img_w + FULL_PHOTO_MAT_SIDE * 2.0).max(168.0).round();
            let total_h = (img_h + FULL_PHOTO_MAT_SIDE + FULL_PHOTO_CAPTION_H + tape_top)
                .max(156.0)
                .round();
            return (total_w, total_h);
        }
    }
    match classify_item_visual(item).0 {
        TileVisualKind::Note => (FULL_NOTE_W, FULL_NOTE_H),
        TileVisualKind::Pdf | TileVisualKind::Document => (FULL_BOOK_W, FULL_BOOK_H),
        TileVisualKind::Audio => (FULL_CASSETTE_W, FULL_CASSETTE_H),
        _ => (FULL_FILE_W, FULL_FILE_H),
    }
}

fn board_padding(full_table: bool) -> (f32, f32, f32) {
    if full_table {
        (FULL_PAD_X, FULL_PAD_TOP, FULL_PAD_BOT)
    } else {
        (BOARD_PAD_X, BOARD_PAD_Y, BOARD_PAD_Y)
    }
}

fn full_table_slotted_grid(
    width: f32,
    viewport_h: f32,
    items: &[&SharedTableItemInfo],
    sizes: &[(f32, f32)],
    snap: &AppSnapshot,
    board: &CoffeeTableBoardState,
) -> (Vec<Rect>, f32) {
    let (pad_x, pad_top, pad_bot) = board_padding(true);
    let usable_w = (width - 2.0 * pad_x).max(260.0);
    let cell_width = ((usable_w - 48.0) / 3.0).clamp(160.0, 272.0);
    let grid_w = cell_width * 3.0 + 48.0;
    let origin_x = ((width - grid_w) * 0.5).max(pad_x);
    let pitch_x = cell_width + 24.0;
    let row_pitch = 292.0;
    let mut bottom = viewport_h;
    let mut grid = Vec::with_capacity(items.len());
    for (item, &(raw_w, raw_h)) in items.iter().zip(sizes) {
        let slot = item.slot.unwrap_or_default().min(4095);
        let col = (slot % 3) as usize;
        let row = (slot / 3) as usize;
        let scale = (cell_width / raw_w).min(1.0);
        let (w, h) = ((raw_w * scale).round(), (raw_h * scale).round());
        let stagger = match (row % 2, col) {
            (0, 1) => 12.0,
            (0, 2) => 4.0,
            (1, 0) => 8.0,
            (1, 2) => -6.0,
            _ => 0.0,
        };
        let rx = origin_x + col as f32 * pitch_x + (cell_width - w) * 0.5;
        let ry = (pad_top + row as f32 * row_pitch + stagger).max(pad_top);
        let rect = Rect::new(rx.round(), ry.round(), w, h);
        let key = item_storage_key(item);
        let y = board
            .optimistic_positions
            .get(&key)
            .map(|p| &p.pos)
            .or_else(|| snap.table_item_positions.get(&key))
            .map_or(rect.y, |pos| pad_top + pos[1] * POSITION_UNIT);
        bottom = bottom.max(y + h + pad_bot);
        grid.push(rect);
    }
    (grid, bottom.ceil())
}

fn full_table_grid(
    width: f32,
    viewport_h: f32,
    items: &[&SharedTableItemInfo],
    sizes: &[(f32, f32)],
    snap: &AppSnapshot,
    board: &CoffeeTableBoardState,
) -> (Vec<Rect>, f32) {
    const GAP_X: f32 = 38.0;
    const GAP_Y: f32 = 30.0;

    if items.iter().any(|it| it.slot.is_some()) {
        return full_table_slotted_grid(width, viewport_h, items, sizes, snap, board);
    }

    let (pad_x, pad_top, pad_bot) = board_padding(true);
    let usable_w = (width - 2.0 * pad_x).max(260.0);
    let max_cols = if usable_w >= 820.0 { 3usize } else { 2usize };
    let mut rows: Vec<Vec<(usize, f32, f32)>> = Vec::new();
    for (idx, &(w, h)) in sizes.iter().enumerate() {
        let new_row = rows.last().is_none_or(|r| {
            r.len() >= max_cols
                || r.iter().map(|&(_, rw, _)| rw).sum::<f32>()
                    + GAP_X * (r.len() as f32)
                    + w
                    > usable_w
        });
        if new_row {
            rows.push(vec![(idx, w, h)]);
        } else if let Some(last) = rows.last_mut() {
            last.push((idx, w, h));
        }
    }

    let row_heights: Vec<f32> = rows
        .iter()
        .map(|r| r.iter().map(|&(_, _, h)| h).fold(0.0_f32, f32::max))
        .collect();
    let total_h: f32 = row_heights.iter().sum::<f32>()
        + GAP_Y * (row_heights.len().saturating_sub(1) as f32);
    let avail_h = (viewport_h - pad_top - pad_bot).max(0.0);
    let start_y = if total_h < avail_h {
        pad_top + (avail_h - total_h) * 0.46
    } else {
        pad_top
    };

    let mut rects = vec![Rect::new(0.0, 0.0, 0.0, 0.0); sizes.len()];
    let mut cur_y = start_y;
    for (r_idx, (row, &rh)) in rows.iter().zip(&row_heights).enumerate() {
        let row_w = row.iter().map(|&(_, w, _)| w).sum::<f32>()
            + GAP_X * (row.len().saturating_sub(1) as f32);
        let row_nudge = if r_idx % 2 == 1 && row_w + 36.0 <= usable_w {
            18.0
        } else {
            0.0
        };
        let mut cur_x = ((width - row_w) * 0.5 + row_nudge).clamp(pad_x, (width - pad_x - row_w).max(pad_x));
        for (c_idx, &(orig_idx, w, h)) in row.iter().enumerate() {
            let stagger = match (r_idx % 2, c_idx % 3) {
                (0, 0) => 4.0,
                (0, 1) => -12.0,
                (0, 2) => 6.0,
                (1, 0) => -6.0,
                (1, 1) => 12.0,
                _ => 0.0,
            };
            let y = (cur_y + (rh - h) * 0.5 + stagger).max(pad_top);
            rects[orig_idx] = Rect::new(cur_x.round(), y.round(), w, h);
            cur_x += w + GAP_X;
        }
        cur_y += rh + GAP_Y;
    }

    let mut bottom = rects
        .iter()
        .map(|r| r.y + r.h + pad_bot)
        .fold((cur_y - GAP_Y).max(pad_top) + pad_bot, f32::max);
    for (idx, item) in items.iter().enumerate() {
        let key = item_storage_key(item);
        if let Some(pos) = board
            .optimistic_positions
            .get(&key)
            .map(|p| &p.pos)
            .or_else(|| snap.table_item_positions.get(&key))
        {
            bottom = bottom.max(pad_top + pos[1] * POSITION_UNIT + sizes[idx].1 + pad_bot);
        }
    }
    (rects, bottom.max(viewport_h).ceil())
}

fn norm_to_card_rect_in(
    nx: f32,
    ny: f32,
    card_w: f32,
    card_h: f32,
    canvas_w: f32,
    canvas_h: f32,
    full_table: bool,
) -> Rect {
    let (pad_x, pad_top, pad_bot) = board_padding(full_table);
    let usable_w = (canvas_w - card_w - pad_x * 2.0).max(0.0);
    let usable_h = (canvas_h - card_h - pad_top - pad_bot).max(0.0);
    let x = pad_x + nx.clamp(0.0, 1.0) * usable_w;
    let y = pad_top + (ny * POSITION_UNIT).clamp(0.0, usable_h);
    Rect::new(x, y, card_w, card_h)
}

fn px_to_norm_in(
    x: f32,
    y: f32,
    card_w: f32,
    card_h: f32,
    canvas_w: f32,
    canvas_h: f32,
    full_table: bool,
) -> (f32, f32) {
    let (pad_x, pad_top, pad_bot) = board_padding(full_table);
    let usable_w = (canvas_w - card_w - pad_x * 2.0).max(1.0);
    let usable_h = (canvas_h - card_h - pad_top - pad_bot).max(1.0);
    (
        ((x - pad_x) / usable_w).clamp(0.0, 1.0),
        (y - pad_top).clamp(0.0, usable_h) / POSITION_UNIT,
    )
}

#[cfg(test)]
fn norm_to_card_rect(
    nx: f32,
    ny: f32,
    card_w: f32,
    card_h: f32,
    canvas_w: f32,
    canvas_h: f32,
) -> Rect {
    norm_to_card_rect_in(nx, ny, card_w, card_h, canvas_w, canvas_h, false)
}

#[cfg(test)]
fn px_to_norm(
    x: f32,
    y: f32,
    card_w: f32,
    card_h: f32,
    canvas_w: f32,
    canvas_h: f32,
) -> (f32, f32) {
    px_to_norm_in(x, y, card_w, card_h, canvas_w, canvas_h, false)
}

fn remove_dot_rect_for(card: Rect, full_table: bool, has_single_photo: bool) -> Rect {
    let top_off = if full_table && has_single_photo {
        FULL_PHOTO_TAPE_TOP + 6.0
    } else {
        4.0
    };
    let right_off = if full_table { 24.0 } else { 22.0 };
    Rect::new(card.x + card.w - right_off, card.y + top_off, 18.0, 18.0)
}

fn point_in_rect(px: f32, py: f32, r: Rect) -> bool {
    px >= r.x && px <= r.x + r.w && py >= r.y && py <= r.y + r.h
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
fn paint_compact_book_card(
    p: &mut Painter<'_>,
    item: &SharedTableItemInfo,
    badge: &str,
    inner: Rect,
    inner_r: f32,
    taken_recently: bool,
) {
    p.fill_gradient(
        inner,
        inner_r,
        GradientShape::Linear(108.),
        &[
            ColorStop::new(Color::hex(0x1B4FD4), 0.0),
            ColorStop::new(Color::hex(0x1646EA), 0.58),
            ColorStop::new(Color::hex(0x173FCA), 1.0),
        ],
    );
    // Miniature spine crease along left edge
    p.rect(
        Rect::new(inner.x, inner.y + 2.0, 3.0, (inner.h - 4.0).max(0.0)),
        Color::hex(0x09185C).alpha(0.45),
    );
    p.rect(
        Rect::new(inner.x + 3.0, inner.y + 1.0, 1.5, (inner.h - 2.0).max(0.0)),
        Color::hex(0xFFFFFF).alpha(0.22),
    );
    // Tiny golden sun + 4 delicate cream wave strokes in lower-right corner
    let sun_cx = inner.x + inner.w - 22.0;
    let sun_cy = inner.y + 32.0;
    p.rounded(
        Rect::new(sun_cx - 9.0, sun_cy - 9.0, 18.0, 18.0),
        9.0,
        Color::hex(0xFFDC71).alpha(0.92),
    );
    for idx in 0..4usize {
        let dy = idx as f32 * 4.2;
        let wy = inner.y + inner.h - 28.0 + dy;
        let mut wave = Path::new();
        wave.move_to(inner.x + 5.0, wy)
            .quad_to(inner.x + inner.w * 0.42, wy - 6.0, inner.x + inner.w - 1.0, wy + 2.0);
        p.stroke_path(
            &wave,
            StrokeStyle::new(0.8),
            Color::hex(0xFCF2D7).alpha(0.32),
        );
    }

    let cream = Color::hex(0xFFF9E1);
    let x = inner.x + 11.0;
    let inner_w = (inner.w - 20.0).max(24.0);
    let mono_f = Font::mono(9.5).bold();
    p.text(mono_f, (x, inner.y + 9.0), badge, cream.alpha(0.88));
    let size_txt = format_bytes(item.total_bytes);
    let sw = p.measure(mono_f, &size_txt);
    p.text(
        mono_f,
        (inner.x + inner.w - sw - 9.0, inner.y + 9.0),
        size_txt,
        cream.alpha(0.85),
    );

    let title_f = Font::ui(12.5).bold();
    let stem = item_title_stem(item);
    p.text(
        title_f,
        (x, inner.y + 31.0),
        truncate_to_width(p, title_f, &stem, inner_w - 24.0),
        cream,
    );

    let meta_f = Font::ui(10.5);
    let (action, icon, col) = if taken_recently {
        ("已拿取", IconName::Check, Color::hex(0x6EE7B7))
    } else if item.is_local {
        ("我放的", IconName::Monitor, cream.alpha(0.82))
    } else if !item.source_online {
        ("离线", IconName::Monitor, cream.alpha(0.68))
    } else if item.files.len() > 1 {
        ("全部拿取", IconName::Download, cream)
    } else {
        ("拿取", IconName::Download, cream)
    };
    let owner = if item.owner_label.is_empty() {
        &item.source
    } else {
        &item.owner_label
    };
    let aw = p.measure(meta_f, action);
    let ax = x + inner_w - aw;
    let ay = inner.y + inner.h - 20.0;
    let short_owner = truncate_to_width(p, meta_f, owner, (inner_w - aw - 20.0).max(24.0));
    p.text(meta_f, (x, ay), short_owner, cream.alpha(0.82));
    p.icon(icon, Rect::new(ax - 14.0, ay + 1.0, 11.0, 11.0), col);
    p.text(meta_f, (ax, ay), action, col);
}

fn paint_compact_cassette_card(
    p: &mut Painter<'_>,
    item: &SharedTableItemInfo,
    inner: Rect,
    inner_r: f32,
    taken_recently: bool,
) {
    // Charcoal shell matching full-tabletop cassette
    p.fill_gradient(
        inner,
        inner_r,
        GradientShape::Linear(162.),
        &[
            ColorStop::new(Color::hex(0x3B3937), 0.0),
            ColorStop::new(Color::hex(0x272625), 0.55),
            ColorStop::new(Color::hex(0x1D1C1B), 1.0),
        ],
    );
    // Cream + sunset-orange label sticker inside shell
    let lbl = Rect::new(inner.x + 6.0, inner.y + 6.0, inner.w - 12.0, inner.h - 28.0);
    p.rounded(lbl, 4.5, Color::hex(0xF6F1DF));
    let band_y = lbl.y + lbl.h * 0.48;
    let band_h = (lbl.y + lbl.h - band_y).max(6.0);
    p.fill_gradient(
        Rect::new(lbl.x, band_y, lbl.w, band_h),
        [0.0, 0.0, 4.0, 4.0],
        GradientShape::Linear(180.),
        &[
            ColorStop::new(Color::hex(0xF26322), 0.0),
            ColorStop::new(Color::hex(0xE03E1A), 1.0),
        ],
    );
    // [A] badge + audio title on cream header strip
    let badge_r = Rect::new(lbl.x + 5.0, lbl.y + 5.0, 14.0, 14.0);
    p.rounded(badge_r, 2.5, Color::hex(0x1D1C1A));
    p.text(
        Font::mono(9.0).bold(),
        (badge_r.x + 4.0, badge_r.y + 2.0),
        "A",
        Color::hex(0xF8F4E6),
    );
    let title_f = Font::ui(11.0).bold();
    let title = truncate_to_width(p, title_f, &item_display_title(item), (lbl.w - 28.0).max(28.0));
    p.text(title_f, (lbl.x + 23.0, lbl.y + 5.0), title, Color::hex(0x1E1C19));

    // Recessed twin-reel window pill
    let win_w = (lbl.w * 0.64).clamp(64.0, 96.0);
    let win_r = Rect::new(lbl.x + (lbl.w - win_w) * 0.5, band_y + 4.0, win_w, 18.0);
    p.rounded(win_r, 9.0, Color::hex(0x1C1A19));
    for rx in [win_r.x + 12.0, win_r.x + win_r.w - 12.0] {
        let ry = win_r.y + win_r.h * 0.5;
        p.rounded(Rect::new(rx - 5.5, ry - 5.5, 11.0, 11.0), 5.5, Color::hex(0xF2EAD5));
        p.rounded(Rect::new(rx - 2.0, ry - 2.0, 4.0, 4.0), 2.0, Color::hex(0x1C1A19));
    }

    // Bottom dark shell strip: owner left, action right
    let meta_f = Font::ui(10.0);
    let cream = Color::hex(0xECE6D8);
    let (action, col) = if taken_recently {
        ("✓ 已拿取", Color::hex(0x6EE7B7))
    } else if item.is_local {
        ("我放的", cream.alpha(0.75))
    } else if !item.source_online {
        ("离线", cream.alpha(0.6))
    } else {
        ("拿取", Color::hex(0xFDBA74))
    };
    let owner = if item.owner_label.is_empty() {
        &item.source
    } else {
        &item.owner_label
    };
    let aw = p.measure(meta_f, action);
    let ay = inner.y + inner.h - 17.0;
    let short_owner = truncate_to_width(p, meta_f, owner, (inner.w - aw - 24.0).max(24.0));
    p.text(meta_f, (inner.x + 9.0, ay), short_owner, cream.alpha(0.78));
    p.text(meta_f, (inner.x + inner.w - aw - 9.0, ay), action, col);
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
    } else if is_book {
        Color::hex(0x1335A8)
    } else if is_audio {
        Color::hex(0x1D1C1B)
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

    if is_book {
        paint_compact_book_card(p, item, &badge, inner, inner_r, taken_recently);
        return;
    }
    if is_audio {
        paint_compact_cassette_card(p, item, inner, inner_r, taken_recently);
        return;
    }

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

    let left_pad = 11.0;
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
        let text_top = if is_note { 21.0 } else { 38.0 };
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
        let lines = wrap_lines(p, font, title.trim(), inner_w, 2);
        for (idx, line) in lines.iter().enumerate() {
            p.text(
                font,
                (x, r.y + text_top + idx as f32 * 17.0),
                truncate_to_width(p, font, line, inner_w),
                ink,
            );
        }
        if is_note {
            let line_y = r.y + text_top + (lines.len().max(1) as f32) * 17.0 + 3.0;
            if line_y <= r.y + r.h - 26.0 {
                let mut underline = Path::new();
                underline.move_to(x + 1.0, line_y + 1.0).quad_to(
                    x + 28.0,
                    line_y - 2.0,
                    x + 60.0_f32.min(inner_w - 6.0),
                    line_y,
                );
                p.stroke_path(
                    &underline,
                    StrokeStyle::new(1.8).cap(LineCap::Round),
                    Color::hex(0x2F4CA9).alpha(0.85),
                );
            }
        }
    } else {
        p.rounded(Rect::new(x, r.y + 11.0, 26.0, 26.0), 7.0, theme.accent.alpha(0.11));
        p.icon(
            type_icon(kind),
            Rect::new(x + 5.0, r.y + 16.0, 16.0, 16.0),
            blue,
        );
        p.text(badge_f, (x + 33.0, r.y + 11.0), short_badge, blue);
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

fn item_title_stem(item: &SharedTableItemInfo) -> String {
    let title = item_display_title(item);
    if item.is_text || item.files.len() > 1 {
        return title;
    }
    if let Some((stem, ext)) = title.rsplit_once('.')
        && !stem.is_empty()
        && ext.len() <= 6
    {
        return stem.to_owned();
    }
    title
}

fn wrap_lines(
    p: &Painter<'_>,
    font: Font,
    text: &str,
    max_w: f32,
    max_lines: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    for raw_para in text.split('\n') {
        let para = raw_para.trim();
        if para.is_empty() {
            continue;
        }
        let mut cur = String::new();
        // Tokenize into indivisible ASCII word/time/number runs vs individual CJK/punctuation chars
        // so tokens like "7:30" never split awkwardly across lines.
        let mut tokens: Vec<String> = Vec::new();
        let mut ascii_run = String::new();
        for ch in para.chars() {
            if ch.is_ascii_alphanumeric() || matches!(ch, ':' | '.' | '-' | '_' | '/' | '@') {
                ascii_run.push(ch);
            } else {
                if !ascii_run.is_empty() {
                    tokens.push(std::mem::take(&mut ascii_run));
                }
                tokens.push(ch.to_string());
            }
        }
        if !ascii_run.is_empty() {
            tokens.push(ascii_run);
        }

        for tok in tokens {
            let trimmed_tok = tok.trim_start();
            // If an unbroken ASCII token (e.g., long URL or filename) exceeds `max_w`,
            // split it character-by-character so it never escapes the card bounds while
            // keeping short tokens like "7:30" intact.
            if p.measure(font, trimmed_tok) > max_w {
                for ch in tok.chars() {
                    let next = if cur.is_empty() {
                        ch.to_string()
                    } else {
                        format!("{cur}{ch}")
                    };
                    if p.measure(font, &next) <= max_w || cur.is_empty() {
                        cur = next;
                    } else {
                        lines.push(cur.trim_end().to_owned());
                        if lines.len() >= max_lines {
                            return lines;
                        }
                        cur = ch.to_string();
                    }
                }
                continue;
            }
            let candidate = if cur.is_empty() {
                trimmed_tok.to_owned()
            } else {
                format!("{cur}{tok}")
            };
            if p.measure(font, &candidate) <= max_w || cur.is_empty() {
                cur = candidate;
            } else {
                lines.push(cur.trim_end().to_owned());
                if lines.len() >= max_lines {
                    return lines;
                }
                trimmed_tok.clone_into(&mut cur);
            }
        }
        if !cur.trim().is_empty() {
            lines.push(cur.trim().to_owned());
            if lines.len() >= max_lines {
                return lines;
            }
        }
    }
    lines
}

fn paint_warm_table_shadow(
    p: &mut Painter<'_>,
    r: Rect,
    radius: f32,
    hovered: bool,
    dragging: bool,
) {
    // Tight physical contact shadow right under the paper edge; soft wide ambient blur
    // is rendered by CPUI's native Gaussian BoxShadow backdrop behind each full-table card.
    let dark = p.theme().is_dark();
    let shadow_base = if dark {
        Color::hex(0x000000)
    } else {
        Color::hex(0x36240D)
    };
    let mult: f32 = if dragging {
        1.25
    } else if hovered {
        1.12
    } else {
        1.0
    };
    p.rounded(
        Rect::new(r.x + 0.5, r.y + 2.0, r.w, r.h),
        radius,
        shadow_base.alpha((0.09_f32 * mult).min(0.22)),
    );
}

fn paint_full_non_photo_card(
    p: &mut Painter<'_>,
    item: &SharedTableItemInfo,
    r: Rect,
    hovered: bool,
    dragging: bool,
    landing_t: f32,
    taken_recently: bool,
) {
    let (kind, badge) = classify_item_visual(item);
    match kind {
        TileVisualKind::Note => {
            paint_full_sticky_note(p, item, r, hovered, dragging, landing_t, taken_recently);
        }
        TileVisualKind::Pdf | TileVisualKind::Document => {
            paint_full_book_card(
                p,
                item,
                &badge,
                r,
                hovered,
                dragging,
                landing_t,
                taken_recently,
            );
        }
        TileVisualKind::Audio => {
            paint_full_cassette_card(p, item, r, hovered, dragging, landing_t, taken_recently);
        }
        _ => {
            paint_full_stationery_card(
                p,
                item,
                kind,
                &badge,
                r,
                hovered,
                dragging,
                landing_t,
                taken_recently,
            );
        }
    }
}

#[allow(clippy::too_many_lines)]
fn paint_full_sticky_note(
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
    let active = hovered || dragging;

    paint_warm_table_shadow(p, r, 4.0, hovered, dragging);

    let corners = [2.0, 2.0, 3.0, 10.0];
    let border = if active {
        theme.accent
    } else if landing_t < 0.98 {
        theme.accent.alpha(0.75)
    } else if dark {
        Color::hex(0x524626)
    } else {
        Color::hex(0xE8D26E)
    };
    p.rounded(r, corners, border);
    let inner = Rect::new(r.x + 1.0, r.y + 1.0, r.w - 2.0, r.h - 2.0);
    let stops = if dark {
        [
            ColorStop::new(Color::hex(0x3B331F), 0.0),
            ColorStop::new(Color::hex(0x342D1B), 0.5),
            ColorStop::new(Color::hex(0x2B2516), 1.0),
        ]
    } else {
        [
            ColorStop::new(Color::hex(0xF6DF7D), 0.0),
            ColorStop::new(Color::hex(0xFFF19D), 0.18),
            ColorStop::new(Color::hex(0xFFE67F), 1.0),
        ]
    };
    p.fill_gradient(inner, [1.5, 1.5, 2.5, 9.0], GradientShape::Linear(175.), &stops);

    // Glossy 3D red pushpin centered near top edge
    let px = r.x + r.w * 0.49;
    let py = r.y + 16.0;
    p.rounded(
        Rect::new(px - 6.0, py - 4.0, 16.0, 16.0),
        8.0,
        Color::hex(0x6B3B0A).alpha(0.32),
    );
    p.rounded(
        Rect::new(px - 7.5, py - 7.5, 15.0, 15.0),
        7.5,
        Color::hex(0xB51F08),
    );
    p.fill_gradient(
        Rect::new(px - 7.5, py - 7.5, 15.0, 15.0),
        7.5,
        GradientShape::Linear(135.),
        &[
            ColorStop::new(Color::hex(0xFFAC8F), 0.0),
            ColorStop::new(Color::hex(0xEB431D), 0.44),
            ColorStop::new(Color::hex(0xA81A06), 1.0),
        ],
    );
    p.rounded(
        Rect::new(px - 4.2, py - 4.8, 3.8, 3.8),
        1.9,
        Color::hex(0xFFFFFF).alpha(0.88),
    );

    // Expressive multi-line note body (airy handwritten weight, word-aware wrap so "7:30" never splits!)
    let ink = if dark {
        Color::hex(0xF9F1D0)
    } else {
        Color::hex(0x2B271D)
    };
    let pad_x = 20.0;
    let font = Font::ui(16.0);
    let lines = wrap_lines(p, font, item.text.trim(), r.w - pad_x * 2.0, 4);
    let mut text_y = r.y + 42.0;
    for line in &lines {
        let shown = truncate_to_width(p, font, line, r.w - pad_x * 2.0);
        p.text(font, (r.x + pad_x, text_y), shown, ink);
        text_y += 25.0;
    }

    // Signature curved cobalt-blue pen underline below the writing
    let line_y = (text_y + 4.0).min(r.y + r.h - 38.0);
    let mut underline = Path::new();
    underline
        .move_to(r.x + pad_x + 2.0, line_y + 2.0)
        .quad_to(
            r.x + pad_x + 48.0,
            line_y - 3.5,
            r.x + (pad_x + 98.0).min(r.w - 34.0),
            line_y + 0.5,
        );
    p.stroke_path(
        &underline,
        StrokeStyle::new(2.2).cap(LineCap::Round),
        Color::hex(0x2F4CA9).alpha(if dark { 0.85 } else { 0.90 }),
    );

    // Owner signature at bottom-right; subtle copy status pill at bottom-left on hover/copied
    let owner = if item.owner_label.is_empty() {
        &item.source
    } else {
        &item.owner_label
    };
    let sig_f = Font::ui(13.0);
    let sig_ink = if dark {
        Color::hex(0xD5BF7D)
    } else {
        Color::hex(0x6F592B)
    };
    let sig = truncate_to_width(p, sig_f, owner, r.w * 0.45);
    let sw = p.measure(sig_f, &sig);
    p.text(
        sig_f,
        (r.x + r.w - sw - 16.0, r.y + r.h - 26.0),
        sig,
        sig_ink,
    );

    if taken_recently || (hovered && !dragging) {
        let lbl = if taken_recently { "✓ 已复制" } else { "点击复制" };
        let bf = Font::ui(10.5).bold();
        let bw = p.measure(bf, lbl) + 14.0;
        let pill = Rect::new(r.x + 14.0, r.y + r.h - 28.0, bw, 19.0);
        let bg = if taken_recently {
            Color::hex(0x059669).alpha(0.92)
        } else {
            Color::hex(0x1E222B).alpha(0.76)
        };
        p.rounded(pill, 9.5, bg);
        p.text(bf, (pill.x + 7.0, pill.y + 3.0), lbl, Color::hex(0xFFFFFF));
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn paint_full_book_card(
    p: &mut Painter<'_>,
    item: &SharedTableItemInfo,
    badge: &str,
    r: Rect,
    hovered: bool,
    dragging: bool,
    landing_t: f32,
    taken_recently: bool,
) {
    let theme = *p.theme();
    let active = hovered || dragging;

    paint_warm_table_shadow(p, r, 4.0, hovered, dragging);

    // Stacked paper page edges peeking cleanly beneath the cobalt cover (crisp 4px book thickness)
    let cover_h = (r.h - 4.0).max(40.0);
    for (dy, col) in [
        (4.0_f32, Color::hex(0x16329B)),
        (3.0, Color::hex(0xCFCBC3)),
        (2.0, Color::hex(0xFFFFFF)),
        (1.0, Color::hex(0xE8E5DC)),
    ] {
        p.rounded(
            Rect::new(r.x + 1.0, r.y + dy, r.w - 2.0, cover_h),
            [3.0, 2.0, 2.0, 3.0],
            col,
        );
    }

    let cover = Rect::new(r.x, r.y, r.w, cover_h);
    let corners = [4.0, 2.0, 2.0, 4.0];
    if active || landing_t < 0.98 {
        p.rounded(
            Rect::new(cover.x - 1.5, cover.y - 1.5, cover.w + 3.0, cover.h + 3.0),
            [5.0, 3.0, 3.0, 5.0],
            theme.accent.alpha(if active { 0.95 } else { 0.55 }),
        );
    }
    p.fill_gradient(
        cover,
        corners,
        GradientShape::Linear(102.),
        &[
            ColorStop::new(Color::hex(0x1B4FD4), 0.0),
            ColorStop::new(Color::hex(0x1646EA), 0.58),
            ColorStop::new(Color::hex(0x173FCA), 1.0),
        ],
    );

    // Book-spine vertical crease shading along left edge
    p.rect(
        Rect::new(cover.x, cover.y + 2.0, 4.0, cover.h - 4.0),
        Color::hex(0x09185C).alpha(0.46),
    );
    p.rect(
        Rect::new(cover.x + 4.0, cover.y + 1.0, 2.0, cover.h - 2.0),
        Color::hex(0xFFFFFF).alpha(0.20),
    );
    p.rect(
        Rect::new(cover.x + 6.0, cover.y + 1.0, 3.0, cover.h - 2.0),
        Color::hex(0x001865).alpha(0.36),
    );
    p.rect(
        Rect::new(cover.x + 9.0, cover.y + 1.0, 2.0, cover.h - 2.0),
        Color::hex(0xFFFFFF).alpha(0.14),
    );
    // Subtle right edge vignette
    p.rect(
        Rect::new(cover.x + cover.w - 4.0, cover.y + 1.0, 4.0, cover.h - 2.0),
        Color::hex(0x020935).alpha(0.16),
    );

    // Lower cover artwork: full golden sun perched above dipping cream ocean wave contours (Tide motif!)
    let wave_top = cover.y + cover.h * 0.56;
    let wave_bot = cover.y + cover.h - 27.0;
    let sun_r = (cover.w * 0.14).clamp(20.0, 27.0);
    let sun_cx = cover.x + cover.w * 0.72;
    let sun_cy = wave_top + sun_r * 0.42;
    p.rounded(
        Rect::new(sun_cx - sun_r, sun_cy - sun_r, sun_r * 2.0, sun_r * 2.0),
        sun_r,
        Color::hex(0xFFDC71),
    );

    let wave_count = 13usize;
    let wave_span = (wave_bot - wave_top).max(32.0);
    for idx in 0..wave_count {
        let frac = idx as f32 / wave_count as f32;
        // Left side swells high while right side dips gracefully under the golden sun!
        let y_l = wave_top + frac * (wave_span - 8.0);
        let ctrl_y = (y_l - (16.0 - frac * 10.0)).clamp(wave_top - 10.0, wave_bot);
        let mid_y = (y_l + 18.0 - frac * 4.0).min(wave_bot);
        let dip_y = (sun_cy + sun_r + 2.0 + frac * (wave_bot - sun_cy - sun_r - 2.0).max(6.0))
            .min(wave_bot);
        let y_r = (dip_y - 10.0 + frac * 6.0).clamp(wave_top + 14.0, wave_bot);

        let mut fill = Path::new();
        fill.move_to(cover.x + 1.0, y_l.min(wave_bot))
            .quad_to(
                cover.x + cover.w * 0.24,
                ctrl_y,
                cover.x + cover.w * 0.52,
                mid_y,
            )
            .quad_to(
                cover.x + cover.w * 0.76,
                dip_y,
                cover.x + cover.w - 1.0,
                y_r,
            )
            .line_to(cover.x + cover.w - 1.0, wave_bot)
            .line_to(cover.x + 1.0, wave_bot)
            .close();
        p.fill_path(&fill, FillRule::NonZero, Color::hex(0x1842D9));

        let mut stroke = Path::new();
        stroke
            .move_to(cover.x + 1.0, y_l.min(wave_bot))
            .quad_to(
                cover.x + cover.w * 0.24,
                ctrl_y,
                cover.x + cover.w * 0.52,
                mid_y,
            )
            .quad_to(
                cover.x + cover.w * 0.76,
                dip_y,
                cover.x + cover.w - 1.0,
                y_r,
            );
        p.stroke_path(
            &stroke,
            StrokeStyle::new(0.85),
            Color::hex(0xFCF2D7).alpha(0.84),
        );
    }

    // Editorial typography header & title
    let cream = Color::hex(0xFFF9E1);
    let left_x = cover.x + 19.0;
    let text_w = cover.w - 31.0;
    let mono_f = Font::mono(9.5).bold();
    p.text(mono_f, (left_x, cover.y + 13.0), "FIELD NOTES", cream.alpha(0.88));
    let owner = if item.owner_label.is_empty() {
        &item.source
    } else {
        &item.owner_label
    };
    let short_owner = truncate_to_width(p, mono_f, owner, 58.0);
    let ow = p.measure(mono_f, &short_owner);
    p.text(
        mono_f,
        (cover.x + cover.w - ow - 12.0, cover.y + 13.0),
        short_owner,
        cream.alpha(0.88),
    );

    let stem = item_title_stem(item);
    let title_f = Font::ui(21.0).bold();
    let title_lines = wrap_lines(p, title_f, &stem, text_w, 2);
    let mut ty = cover.y + 39.0;
    for line in &title_lines {
        let shown = truncate_to_width(p, title_f, line, text_w);
        p.text(title_f, (left_x, ty), shown, cream);
        ty += 27.0;
    }

    // Bottom imprint bar: format left, size / action right
    let imp_y = cover.y + cover.h - 20.0;
    p.text(mono_f, (left_x, imp_y), badge, cream.alpha(0.92));
    let right_lbl = if taken_recently {
        "✓ 已拿取".to_owned()
    } else if !item.is_local && hovered && !dragging {
        if item.source_online {
            "点击拿取".to_owned()
        } else {
            "来源离线".to_owned()
        }
    } else {
        format_bytes(item.total_bytes)
    };
    let rw = p.measure(mono_f, &right_lbl);
    p.text(
        mono_f,
        (cover.x + cover.w - rw - 12.0, imp_y),
        right_lbl,
        if taken_recently {
            Color::hex(0x6EE7B7)
        } else {
            cream.alpha(0.94)
        },
    );
}

#[allow(clippy::too_many_lines)]
fn paint_full_cassette_card(
    p: &mut Painter<'_>,
    item: &SharedTableItemInfo,
    r: Rect,
    hovered: bool,
    dragging: bool,
    landing_t: f32,
    taken_recently: bool,
) {
    let theme = *p.theme();
    let active = hovered || dragging;

    paint_warm_table_shadow(p, r, 12.0, hovered, dragging);

    // Charcoal metallic cassette plastic shell
    let shell_border = if active {
        theme.accent
    } else if landing_t < 0.98 {
        theme.accent.alpha(0.8)
    } else {
        Color::hex(0x2B2A28)
    };
    p.rounded(r, 12.0, shell_border);
    let body = Rect::new(r.x + 2.0, r.y + 2.0, r.w - 4.0, r.h - 4.0);
    p.fill_gradient(
        body,
        10.0,
        GradientShape::Linear(145.),
        &[
            ColorStop::new(Color::hex(0x605C56), 0.0),
            ColorStop::new(Color::hex(0x3C3C3A), 0.34),
            ColorStop::new(Color::hex(0x202120), 0.70),
            ColorStop::new(Color::hex(0x3E3E3B), 1.0),
        ],
    );
    // Recessed dark bezel inside shell
    p.rounded(
        Rect::new(r.x + 5.0, r.y + 5.0, r.w - 10.0, r.h - 10.0),
        8.0,
        Color::hex(0x181818),
    );
    p.fill_gradient(
        Rect::new(r.x + 7.0, r.y + 7.0, r.w - 14.0, r.h - 14.0),
        7.0,
        GradientShape::Linear(150.),
        &[
            ColorStop::new(Color::hex(0x474542), 0.0),
            ColorStop::new(Color::hex(0x2A2A29), 0.65),
            ColorStop::new(Color::hex(0x363634), 1.0),
        ],
    );

    // 4 tiny metallic corner screws
    for (sx, sy) in [
        (r.x + 9.0, r.y + 9.0),
        (r.x + r.w - 13.0, r.y + 9.0),
        (r.x + 9.0, r.y + r.h - 13.0),
        (r.x + r.w - 13.0, r.y + r.h - 13.0),
    ] {
        p.rounded(Rect::new(sx, sy, 4.5, 4.5), 2.25, Color::hex(0x9E9A92));
        p.rounded(
            Rect::new(sx + 1.2, sy + 1.2, 2.0, 2.0),
            1.0,
            Color::hex(0x1A1918),
        );
    }

    // Cream & retro sunset-stripe sticker label
    let lbl = Rect::new(r.x + 13.0, r.y + 12.0, r.w - 26.0, r.h - 44.0);
    p.rounded(lbl, [7.0, 7.0, 12.0, 12.0], Color::hex(0x1E1E1E));
    let li = Rect::new(lbl.x + 1.5, lbl.y + 1.5, lbl.w - 3.0, lbl.h - 3.0);
    p.fill_gradient(
        li,
        [6.0, 6.0, 10.5, 10.5],
        GradientShape::Linear(180.),
        &[
            ColorStop::new(Color::hex(0xFFF8DC), 0.0),
            ColorStop::new(Color::hex(0xFFF8DC), 0.45),
            ColorStop::new(Color::hex(0xFE8739), 0.46),
            ColorStop::new(Color::hex(0xFD5A25), 0.66),
            ColorStop::new(Color::hex(0xF23213), 0.84),
            ColorStop::new(Color::hex(0xEDDBB8), 0.85),
            ColorStop::new(Color::hex(0xEDDBB8), 1.0),
        ],
    );

    // Side [A] badge + audio title + right marker
    let side_badge = Rect::new(li.x + 8.0, li.y + 6.0, 18.0, 18.0);
    p.rounded(side_badge, 3.0, Color::hex(0x27251F));
    let bf = Font::ui(11.0).bold();
    p.text(bf, (side_badge.x + 5.0, side_badge.y + 2.5), "A", Color::hex(0xFEF1D7));

    let title_f = Font::ui(12.5).bold();
    let title = truncate_to_width(p, title_f, &item_display_title(item), li.w - 72.0);
    p.text(title_f, (side_badge.x + 24.0, li.y + 7.5), title, Color::hex(0x1D1C1A));

    let dur_txt = if taken_recently { "✓" } else { "60" };
    let dw = p.measure(bf, dur_txt);
    p.text(
        bf,
        (li.x + li.w - dw - 8.0, li.y + 8.0),
        dur_txt,
        if taken_recently {
            Color::hex(0x059669)
        } else {
            Color::hex(0x34312B)
        },
    );
    p.line(
        (li.x + 8.0, li.y + 28.0),
        (li.x + li.w - 8.0, li.y + 28.0),
        1.0,
        Color::hex(0x282620).alpha(0.42),
    );

    // Recessed dark oval twin-reel window
    let win_w = (li.w - 42.0).clamp(112.0, 152.0);
    let win_h = 36.0;
    let win = Rect::new(
        li.x + (li.w - win_w) * 0.5,
        li.y + li.h - win_h - 10.0,
        win_w,
        win_h,
    );
    p.rounded(win, 18.0, Color::hex(0x121211));
    p.rounded(
        Rect::new(win.x + 2.0, win.y + 2.0, win.w - 4.0, win.h - 4.0),
        16.0,
        Color::hex(0x282522),
    );

    // Central tape spool level window + tick marks
    let mid_win = Rect::new(win.x + 36.0, win.y + 6.0, (win.w - 72.0).max(20.0), win.h - 12.0);
    p.rounded(mid_win, 3.0, Color::hex(0x52392C));
    let ticks = 5usize;
    for t in 1..ticks {
        let tx = mid_win.x + (t as f32 / ticks as f32) * mid_win.w;
        p.line(
            (tx, mid_win.y + 5.0),
            (tx, mid_win.y + mid_win.h - 5.0),
            1.1,
            Color::hex(0xFFFFFF).alpha(0.45),
        );
    }

    // Twin geared white/cream cassette reels
    for cx in [win.x + 18.0, win.x + win.w - 18.0] {
        let cy = win.y + win.h * 0.5;
        p.rounded(
            Rect::new(cx - 12.5, cy - 12.5, 25.0, 25.0),
            12.5,
            Color::hex(0x0D0D0C),
        );
        p.rounded(
            Rect::new(cx - 11.0, cy - 11.0, 22.0, 22.0),
            11.0,
            Color::hex(0xEBDEC3),
        );
        p.rounded(
            Rect::new(cx - 6.5, cy - 6.5, 13.0, 13.0),
            6.5,
            Color::hex(0x242321),
        );
        for spoke in 0..6 {
            let ang = (spoke as f32) * std::f32::consts::TAU / 6.0;
            let (s, c) = ang.sin_cos();
            p.line(
                (cx + c * 4.0, cy + s * 4.0),
                (cx + c * 9.5, cy + s * 9.5),
                2.0,
                Color::hex(0xEBDEC3),
            );
        }
    }

    // Trapezoidal cassette bottom lip with twin alignment guide holes
    let lip_y0 = r.y + r.h - 27.0;
    let lip_y1 = r.y + r.h - 2.0;
    let lip_x0 = r.x + r.w * 0.17;
    let lip_x1 = r.x + r.w * 0.83;
    let mut lip = Path::new();
    lip.move_to(lip_x0 + 10.0, lip_y0)
        .line_to(lip_x1 - 10.0, lip_y0)
        .line_to(lip_x1, lip_y1)
        .line_to(lip_x0, lip_y1)
        .close();
    p.fill_path_gradient(
        &lip,
        FillRule::NonZero,
        GradientShape::Linear(180.),
        &[
            ColorStop::new(Color::hex(0x64615B), 0.0),
            ColorStop::new(Color::hex(0x41403D), 0.3),
            ColorStop::new(Color::hex(0x2D2C2B), 1.0),
        ],
        Rect::new(lip_x0, lip_y0, lip_x1 - lip_x0, lip_y1 - lip_y0),
    );
    for hx in [lip_x0 + 26.0, lip_x1 - 26.0] {
        let hy = f32::midpoint(lip_y0, lip_y1) + 1.0;
        p.rounded(Rect::new(hx - 4.5, hy - 4.5, 9.0, 9.0), 4.5, Color::hex(0xB8A280));
        p.rounded(Rect::new(hx - 3.2, hy - 3.2, 6.4, 6.4), 3.2, Color::hex(0x161514));
    }

    if hovered && !dragging && !item.is_local {
        let tag = if taken_recently {
            "✓ 已拿取"
        } else if !item.source_online {
            "来源离线"
        } else {
            "点击拿取"
        };
        let tf = Font::ui(10.0).bold();
        let tw = p.measure(tf, tag) + 14.0;
        let pill = Rect::new(r.x + (r.w - tw) * 0.5, lip_y0 + 3.0, tw, 18.0);
        p.rounded(pill, 9.0, Color::hex(0x284EF5).alpha(0.92));
        p.text(tf, (pill.x + 7.0, pill.y + 3.0), tag, Color::hex(0xFFFFFF));
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_full_stationery_card(
    p: &mut Painter<'_>,
    item: &SharedTableItemInfo,
    kind: TileVisualKind,
    badge: &str,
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

    paint_warm_table_shadow(p, r, 7.0, hovered, dragging);

    let rim = if active {
        theme.accent
    } else if landing_t < 0.98 {
        theme.accent.alpha(0.75)
    } else if dark {
        theme.border_strong
    } else {
        Color::hex(0xDDD6C8)
    };
    p.rounded(r, 7.0, rim);
    let inner = Rect::new(r.x + 1.0, r.y + 1.0, r.w - 2.0, r.h - 2.0);
    if dark {
        p.rounded(inner, 6.0, theme.surface);
    } else {
        p.fill_gradient(
            inner,
            6.0,
            GradientShape::Linear(155.),
            &[
                ColorStop::new(Color::hex(0xFDFDF9), 0.0),
                ColorStop::new(Color::hex(0xF7F4EC), 1.0),
            ],
        );
    }

    let x = r.x + 16.0;
    let inner_w = r.w - 32.0;
    p.rounded(Rect::new(x, r.y + 16.0, 32.0, 32.0), 8.0, theme.accent.alpha(0.11));
    p.icon(type_icon(kind), Rect::new(x + 7.0, r.y + 23.0, 18.0, 18.0), blue);

    let bf = Font::ui(11.0).bold();
    p.text(bf, (x + 40.0, r.y + 17.0), badge, blue);
    let meta_f = Font::ui(11.0);
    p.text(
        meta_f,
        (x + 40.0, r.y + 33.0),
        format_bytes(item.total_bytes),
        theme.muted_foreground,
    );

    let title_f = Font::ui(14.0).bold();
    let lines = wrap_lines(p, title_f, &item_display_title(item), inner_w, 2);
    for (idx, line) in lines.iter().enumerate() {
        let shown = truncate_to_width(p, title_f, line, inner_w);
        p.text(title_f, (x, r.y + 58.0 + idx as f32 * 20.0), shown, theme.foreground);
    }

    let owner = if item.owner_label.is_empty() {
        &item.source
    } else {
        &item.owner_label
    };
    let action = if taken_recently {
        "✓ 已拿取"
    } else if item.is_text {
        "复制"
    } else if item.is_local {
        "我放的"
    } else if !item.source_online {
        "离线"
    } else if item.files.len() > 1 {
        "全部拿取"
    } else {
        "拿取"
    };
    let aw = p.measure(meta_f, action);
    let ay = r.y + r.h - 24.0;
    p.text(
        meta_f,
        (x, ay),
        truncate_to_width(p, meta_f, owner, inner_w - aw - 12.0),
        theme.muted_foreground,
    );
    p.text(
        meta_f,
        (x + inner_w - aw, ay),
        action,
        if taken_recently {
            Color::hex(0x059669)
        } else if item.is_local {
            theme.muted_foreground
        } else {
            blue
        },
    );
}

/// Fits the hero photo strictly inside the Polaroid print mat while preserving its exact
/// natural aspect ratio, so the visible frame stays inside `card` with zero stretching.
fn photo_image_rect_for(card: Rect, bmp: &Bitmap, full_table: bool, single_photo: bool) -> Rect {
    let (well_x, well_y, well_w, well_h) = if full_table {
        let tape_top = if single_photo {
            FULL_PHOTO_TAPE_TOP
        } else {
            0.0
        };
        let side = FULL_PHOTO_MAT_SIDE.min(card.w * 0.12);
        let cap = FULL_PHOTO_CAPTION_H.min(card.h * 0.28);
        (
            card.x + side,
            card.y + tape_top + side,
            (card.w - side * 2.0).max(8.0),
            (card.h - tape_top - side - cap).max(8.0),
        )
    } else {
        let inset = 4.0_f32.min(card.w * 0.1).min(card.h * 0.1);
        let bottom = (inset + 4.0).min(card.h * 0.18);
        (
            card.x + inset,
            card.y + inset,
            (card.w - inset * 2.0).max(8.0),
            (card.h - inset - bottom).max(8.0),
        )
    };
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

#[cfg(test)]
fn photo_image_rect(card: Rect, bmp: &Bitmap) -> Rect {
    photo_image_rect_for(card, bmp, false, true)
}

#[derive(Clone, Copy)]
struct PhotoPaintState {
    hovered: bool,
    dragging: bool,
    taken_recently: bool,
    full_table: bool,
    single_photo: bool,
}

fn paint_photo_card_chrome(
    p: &mut Painter<'_>,
    r: Rect,
    state: PhotoPaintState,
    landing_t: f32,
) {
    let theme = *p.theme();
    let dark = theme.is_dark();
    let active = state.hovered || state.dragging;

    let paper = if state.full_table && state.single_photo {
        Rect::new(
            r.x,
            r.y + FULL_PHOTO_TAPE_TOP,
            r.w,
            (r.h - FULL_PHOTO_TAPE_TOP).max(16.0),
        )
    } else {
        r
    };
    let corner_r = if state.full_table { 2.5 } else { 9.0 };

    if state.full_table {
        paint_warm_table_shadow(p, paper, corner_r, state.hovered, state.dragging);
    } else {
        // Tactile multi-layer warm photo print drop shadow
        let shadow_base = if dark {
            Color::hex(0x000000)
        } else {
            Color::hex(0x3A2914)
        };
        let lift_y = if state.dragging {
            9.0
        } else if state.hovered {
            5.5
        } else {
            3.5
        };
        for (spread, alpha) in [(4.5_f32, 0.05_f32), (2.2, 0.085), (0.8, 0.12)] {
            let mult = if state.dragging {
                1.45
            } else if state.hovered {
                1.2
            } else {
                1.0
            };
            p.rounded(
                Rect::new(
                    paper.x - spread * 0.35,
                    paper.y + lift_y + spread * 0.35,
                    paper.w + spread * 0.7,
                    paper.h + spread * 0.55,
                ),
                corner_r + spread * 0.35,
                shadow_base.alpha((alpha * mult).min(0.30)),
            );
        }
    }

    // Polaroid mat stays strictly within `r` so visible frame and hit-test rect match 1:1.
    let rim_col = if active {
        theme.accent
    } else if landing_t < 0.98 {
        theme.accent.alpha(0.85)
    } else if dark {
        Color::hex(0x4E5B7A)
    } else {
        Color::hex(0xDFD9CE)
    };
    p.rounded(paper, corner_r, rim_col);
    let stroke = if active { 2.0 } else { 1.0 };
    let mat_inner = Rect::new(
        paper.x + stroke,
        paper.y + stroke,
        (paper.w - stroke * 2.0).max(0.0),
        (paper.h - stroke * 2.0).max(0.0),
    );
    if dark {
        p.rounded(mat_inner, (corner_r - 0.5).max(1.5), Color::hex(0x2F384E));
    } else if state.full_table {
        p.fill_gradient(
            mat_inner,
            (corner_r - 0.5).max(1.5),
            GradientShape::Linear(135.),
            &[
                ColorStop::new(Color::hex(0xFFFFFF), 0.0),
                ColorStop::new(Color::hex(0xF7F6F1), 1.0),
            ],
        );
    } else {
        p.rounded(mat_inner, (corner_r - 0.5).max(1.5), Color::hex(0xFAF8F3));
    }
}

fn paint_photo_tape_overlay(p: &mut Painter<'_>, r: Rect, full_table: bool) {
    if p.theme().is_dark() || r.w < 88.0 {
        return;
    }
    if full_table {
        // Serrated translucent masking tape straddling the top edge of the white Polaroid print
        // (strictly contained inside `r.y .. r.y + 23.0`, zero hit-test overhang!).
        let tw = (r.w * 0.36).clamp(68.0, 96.0);
        let th = 22.0;
        let x0 = r.x + (r.w - tw) * 0.5;
        let x1 = x0 + tw;
        let y0 = r.y + 1.0;
        let y1 = y0 + th;
        let teeth = 6usize;
        let step = th / teeth as f32;
        let mut path = Path::new();
        path.move_to(x0, y0).line_to(x1, y0);
        for i in 0..teeth {
            let ym = y0 + (i as f32 + 0.5) * step;
            let ye = y0 + (i as f32 + 1.0) * step;
            path.line_to(x1 - 2.0, ym).line_to(x1, ye);
        }
        path.line_to(x0, y1);
        for i in (0..teeth).rev() {
            let ym = y0 + (i as f32 + 0.5) * step;
            let ye = y0 + i as f32 * step;
            path.line_to(x0 + 2.0, ym).line_to(x0, ye);
        }
        path.close();
        p.fill_path_gradient(
            &path,
            FillRule::NonZero,
            GradientShape::Linear(82.),
            &[
                ColorStop::new(Color::hex(0xD5CBB0).alpha(0.76), 0.0),
                ColorStop::new(Color::hex(0xEEE6CE).alpha(0.70), 0.45),
                ColorStop::new(Color::hex(0xDDD5B8).alpha(0.75), 1.0),
            ],
            Rect::new(x0, y0, tw, th),
        );
        p.line(
            (x0 + 2.0, y0 + 1.0),
            (x1 - 2.0, y0 + 1.0),
            1.0,
            Color::hex(0xFFFFFF).alpha(0.45),
        );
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

fn paint_full_photo_caption(
    p: &mut Painter<'_>,
    item: &SharedTableItemInfo,
    r: Rect,
    state: PhotoPaintState,
) {
    let dark = p.theme().is_dark();
    let cap_y = r.y + r.h - FULL_PHOTO_CAPTION_H + 11.0;
    let title_f = Font::ui(14.0).bold();
    let meta_f = Font::ui(11.0);
    let ink = if dark {
        Color::hex(0xF1F5F9)
    } else {
        Color::hex(0x1B1A18)
    };
    let sub_ink = if dark {
        Color::hex(0x94A3B8)
    } else {
        Color::hex(0x6F6A62)
    };
    let owner = if item.owner_label.is_empty() {
        &item.source
    } else {
        &item.owner_label
    };
    let (_, badge) = classify_item_visual(item);
    let right_txt = if state.taken_recently {
        "✓ 已拿取".to_owned()
    } else if !item.is_local && state.hovered && !state.dragging {
        if !item.source_online {
            "来源离线".to_owned()
        } else if item.files.len() > 1 {
            "全部拿取".to_owned()
        } else {
            "点击拿取".to_owned()
        }
    } else {
        format!("{owner} · {badge}")
    };
    let right_max = ((r.w - 28.0) * 0.44).max(48.0);
    let right_shown = truncate_to_width(p, meta_f, &right_txt, right_max);
    let rw = p.measure(meta_f, &right_shown);
    let title_max = (r.w - 28.0 - rw - 10.0).max(40.0);
    let caption = truncate_to_width(p, title_f, &item_title_stem(item), title_max);
    p.text(title_f, (r.x + 14.0, cap_y - 1.0), caption, ink);
    p.text(
        meta_f,
        (r.x + r.w - rw - 14.0, cap_y + 2.0),
        right_shown,
        if state.taken_recently {
            Color::hex(0x059669)
        } else if !item.is_local && state.hovered && !state.dragging {
            brand_ink(p.theme())
        } else {
            sub_ink
        },
    );
}

fn paint_compact_photo_overlay(
    p: &mut Painter<'_>,
    item: &SharedTableItemInfo,
    r: Rect,
    state: PhotoPaintState,
) {
    if state.hovered && !state.dragging {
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
            let lbl = if state.taken_recently {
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
                if state.taken_recently {
                    Color::hex(0x34D399)
                } else {
                    Color::hex(0xFFFFFF)
                },
            );
        }
    } else if !item.is_local && !state.dragging {
        let lbl = if state.taken_recently {
            "✓"
        } else if item.files.len() > 1 {
            "全部拿取"
        } else {
            "拿取"
        };
        let f = Font::ui(9.5).bold();
        let bw = (p.measure(f, lbl) + 12.0).max(24.0);
        let pill = Rect::new(r.x + r.w - bw - 5.0, r.y + r.h - 23.0, bw, 18.0);
        let bg = if state.taken_recently {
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
}

fn paint_photo_card_overlay(
    p: &mut Painter<'_>,
    item: &SharedTableItemInfo,
    r: Rect,
    state: PhotoPaintState,
) {
    let paper_top = if state.full_table && state.single_photo {
        r.y + FULL_PHOTO_TAPE_TOP
    } else {
        r.y
    };

    // Stack count badge in top-right (macOS pile indicator)
    if item.files.len() > 1 && !(item.is_local && state.hovered && !state.dragging) {
        let count_txt = format!("{}", item.files.len());
        let bf = Font::ui(10.0).bold();
        let bw = (p.measure(bf, &count_txt) + 12.0).max(22.0);
        let inset = if state.full_table { 8.0 } else { 5.0 };
        let pill = Rect::new(r.x + r.w - bw - inset, paper_top + inset, bw, 18.0);
        p.rounded(pill, 9.0, Color::hex(0x0F172A).alpha(0.76));
        let tw = p.measure(bf, &count_txt);
        p.text(
            bf,
            (pill.x + (pill.w - tw) * 0.5, pill.y + 3.0),
            &count_txt,
            Color::hex(0xFFFFFF),
        );
    }

    if state.full_table {
        paint_full_photo_caption(p, item, r, state);
    } else {
        paint_compact_photo_overlay(p, item, r, state);
    }

    // Hover remove dot for local items
    if item.is_local && state.hovered && !state.dragging {
        let dot = remove_dot_rect_for(r, state.full_table, state.single_photo);
        p.rounded(dot, 9.0, Color::hex(0xEF4444).alpha(0.92));
        p.icon(
            IconName::Close,
            Rect::new(dot.x + 3.0, dot.y + 3.0, 12.0, 12.0),
            Color::hex(0xFFFFFF),
        );
    }
}

fn paint_sunbeams(p: &mut Painter<'_>, width: f32, y0: f32, vis_h: f32) {
    // Softly feathered diagonal afternoon window light & shadow ribbons
    let slant = vis_h * 0.52;
    let bands = [
        (width * 0.14, width * 0.055, 0.042_f32),
        (width * 0.30, width * 0.032, 0.032),
        (width * 0.84, width * 0.048, 0.036),
    ];
    for (x0, bw, peak_alpha) in bands {
        for (expand, a_frac) in [
            (46.0_f32, 0.12_f32),
            (28.0, 0.16),
            (15.0, 0.22),
            (6.0, 0.28),
            (0.0, 0.26),
        ] {
            let mut path = Path::new();
            path.move_to(x0 - expand, y0 - 10.0)
                .line_to(x0 + bw + expand, y0 - 10.0)
                .line_to(x0 + bw - slant + expand, y0 + vis_h + 10.0)
                .line_to(x0 - slant - expand, y0 + vis_h + 10.0)
                .close();
            p.fill_path(
                &path,
                FillRule::NonZero,
                Color::hex(0x5B503D).alpha(peak_alpha * a_frac),
            );
        }
    }
}

fn paint_foliage_shadows(p: &mut Painter<'_>, width: f32, y0: f32, vis_h: f32) {
    // Dreamy out-of-focus botanical plant shadows cast gently from top-right and bottom-left corners
    let draw_leaf = |p: &mut Painter<'_>,
                     base: (f32, f32),
                     tip: (f32, f32),
                     bulge: f32,
                     alpha: f32| {
        let dx = tip.0 - base.0;
        let dy = tip.1 - base.1;
        let len = dx.hypot(dy).max(1.0);
        let nx = -dy / len;
        let ny = dx / len;
        let mx = f32::midpoint(base.0, tip.0);
        let my = f32::midpoint(base.1, tip.1);
        for (scale, tip_ext, a_mult) in [
            (2.05_f32, 16.0_f32, 0.12_f32),
            (1.65, 10.0, 0.18),
            (1.30, 5.0, 0.24),
            (0.98, 0.0, 0.28),
        ] {
            let b = bulge * scale;
            let tx = tip.0 + (dx / len) * tip_ext;
            let ty = tip.1 + (dy / len) * tip_ext;
            let mut leaf = Path::new();
            leaf.move_to(base.0, base.1)
                .quad_to(mx + nx * b, my + ny * b, tx, ty)
                .quad_to(mx - nx * b, my - ny * b, base.0, base.1)
                .close();
            p.fill_path(
                &leaf,
                FillRule::NonZero,
                Color::hex(0x544734).alpha(alpha * a_mult),
            );
        }
    };

    // Top-right palm/ficus frond shadows
    let tr = (width + 24.0, y0 - 18.0);
    for (tx, ty, bulge) in [
        (width - 155.0, y0 + 128.0, 28.0),
        (width - 210.0, y0 + 62.0, 24.0),
        (width - 96.0, y0 + 215.0, 26.0),
        (width - 36.0, y0 + 255.0, 22.0),
    ] {
        draw_leaf(p, tr, (tx, ty), bulge, 0.055);
    }

    // Bottom-left gentle leaf shadow cluster
    let y1 = y0 + vis_h;
    let bl = (-26.0, y1 + 20.0);
    for (tx, ty, bulge) in [
        (148.0, y1 - 122.0, 28.0),
        (205.0, y1 - 58.0, 23.0),
        (78.0, y1 - 205.0, 24.0),
    ] {
        draw_leaf(p, bl, (tx, ty), bulge, 0.044);
    }
}

pub(crate) fn paint_full_tabletop_backdrop(p: &mut Painter<'_>, dropping: bool) {
    paint_full_tabletop_backdrop_in(p, dropping, None);
}

#[allow(clippy::too_many_lines)]
fn paint_full_tabletop_backdrop_in(
    p: &mut Painter<'_>,
    dropping: bool,
    visible_y: Option<(f32, f32)>,
) {
    let (width, height) = p.size();
    let theme = *p.theme();
    let dark = theme.is_dark();
    p.opaque();
    let (vy0, vy1) = match visible_y {
        Some((a, b)) => {
            let y0 = a.clamp(0.0, height);
            let y1 = b.clamp(y0, height).min(y0 + 2400.0);
            (y0, y1)
        }
        None => (0.0, height.min(2400.0)),
    };
    let vis_h = (vy1 - vy0).max(1.0);

    if dark {
        p.rect(Rect::new(0.0, 0.0, width, height), theme.background);
    } else {
        // C-scheme full-bleed sunlit linen tabletop
        p.fill_gradient(
            Rect::new(0.0, 0.0, width, height),
            0.0,
            GradientShape::Linear(112.),
            &[
                ColorStop::new(Color::hex(0xEAE6DC), 0.0),
                ColorStop::new(Color::hex(0xF7F4EC), 0.34),
                ColorStop::new(Color::hex(0xF2EFE7), 0.68),
                ColorStop::new(Color::hex(0xE8E4DA), 1.0),
            ],
        );
        // Warm afternoon daylight bloom inside the visible viewport band
        let side = width.max(vis_h) * 1.05;
        p.fill_gradient(
            Rect::new(
                width * 0.54 - side * 0.5,
                vy0 + vis_h * 0.34 - side * 0.5,
                side,
                side,
            ),
            side * 0.5,
            GradientShape::Radial,
            &[
                ColorStop::new(Color::hex(0xFFFDF7).alpha(0.72), 0.0),
                ColorStop::new(Color::hex(0xFFFDF7).alpha(0.24), 0.52),
                ColorStop::new(Color::hex(0xFFFDF7).alpha(0.0), 1.0),
            ],
        );
        paint_sunbeams(p, width, vy0, vis_h);
        paint_foliage_shadows(p, width, vy0, vis_h);

        // Organic subtle paper grain clipped strictly to the visible viewport band
        // so sparse/tall scroll extents remain O(viewport) per frame.
        let row_start = ((vy0 - 14.0).max(0.0) / 22.0).floor() as u32;
        let row_end = (((vy1 - 6.0).max(0.0) - 14.0).max(0.0) / 22.0).ceil() as u32;
        for row_i in row_start..=row_end {
            let gy = 14.0 + row_i as f32 * 22.0;
            if gy >= height - 6.0 || gy > vy1 + 22.0 {
                break;
            }
            let mut gx = 14.0;
            let mut col_i = 0u32;
            while gx < width - 6.0 {
                let h = row_i
                    .wrapping_mul(374_761_393)
                    .wrapping_add(col_i.wrapping_mul(668_265_263))
                    ^ 0x5BF0_3635;
                let jx = (h & 7) as f32 * 1.4 - 4.9;
                let jy = ((h >> 4) & 7) as f32 * 1.4 - 4.9;
                let tint = if (h & 8) == 0 {
                    Color::hex(0x5E4E36).alpha(0.032)
                } else {
                    Color::hex(0xFFFFFF).alpha(0.055)
                };
                p.rect(Rect::new(gx + jx, gy + jy, 1.4, 1.4), tint);
                gx += 22.0;
                col_i += 1;
            }
        }
    }

    if dropping {
        let inset = 14.0;
        let dr = Rect::new(
            inset,
            vy0 + inset,
            (width - inset * 2.0).max(0.0),
            (vis_h - inset * 2.0).max(0.0),
        );
        p.rounded(dr, 20.0, Color::hex(0xE9EEFF).alpha(0.72));
        let mut border_path = Path::new();
        let rad = 20.0;
        border_path
            .move_to(dr.x + rad, dr.y)
            .line_to(dr.x + dr.w - rad, dr.y)
            .quad_to(dr.x + dr.w, dr.y, dr.x + dr.w, dr.y + rad)
            .line_to(dr.x + dr.w, dr.y + dr.h - rad)
            .quad_to(dr.x + dr.w, dr.y + dr.h, dr.x + dr.w - rad, dr.y + dr.h)
            .line_to(dr.x + rad, dr.y + dr.h)
            .quad_to(dr.x, dr.y + dr.h, dr.x, dr.y + dr.h - rad)
            .line_to(dr.x, dr.y + rad)
            .quad_to(dr.x, dr.y, dr.x + rad, dr.y)
            .close();
        let dashes = [8.0, 6.0];
        p.stroke_path(
            &border_path,
            StrokeStyle::new(2.0).cap(LineCap::Round).dash(&dashes, 0.0),
            theme.accent,
        );
    }
}

fn paint_board(
    p: &mut Painter<'_>,
    dropping: bool,
    full_table: bool,
    visible_y: Option<(f32, f32)>,
) {
    if full_table {
        paint_full_tabletop_backdrop_in(p, dropping, visible_y);
        return;
    }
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
    let (vy0, vy1) = match visible_y {
        Some((a, b)) => {
            let y0 = a.clamp(0.0, height);
            let y1 = b.clamp(y0, height).min(y0 + 1600.0);
            (y0, y1)
        }
        None => (0.0, height.min(1600.0)),
    };
    if dark {
        p.rounded(inner, 13.0, theme.background);
    } else {
        p.fill_gradient(
            inner,
            13.0,
            GradientShape::Linear(118.),
            &[
                ColorStop::new(Color::hex(0xEFECE3), 0.0),
                ColorStop::new(Color::hex(0xF6F3EB), 0.42),
                ColorStop::new(Color::hex(0xEBE7DC), 1.0),
            ],
        );
        let side = width.max(vy1 - vy0) * 0.95;
        p.fill_gradient(
            Rect::new((width - side) * 0.5, vy0 - side * 0.25, side, side),
            side * 0.5,
            GradientShape::Radial,
            &[
                ColorStop::new(Color::hex(0xFFFDF7).alpha(0.62), 0.0),
                ColorStop::new(Color::hex(0xFFFDF7).alpha(0.18), 0.55),
                ColorStop::new(Color::hex(0xFFFDF7).alpha(0.0), 1.0),
            ],
        );
        // Viewport-clipped warm linen paper grain matching the main sunlit tabletop
        let row_start = ((vy0 - 12.0).max(0.0) / 22.0).floor() as u32;
        let row_end = (((vy1 - 6.0).max(0.0) - 12.0).max(0.0) / 22.0).ceil() as u32;
        for row_i in row_start..=row_end {
            let gy = 12.0 + row_i as f32 * 22.0;
            if gy >= height - 6.0 || gy > vy1 + 22.0 {
                break;
            }
            let mut gx = 12.0;
            let mut col_i = 0u32;
            while gx < width - 6.0 {
                let h = row_i
                    .wrapping_mul(374_761_393)
                    .wrapping_add(col_i.wrapping_mul(668_265_263))
                    ^ 0x5BF0_3635;
                let jx = (h & 7) as f32 * 1.2 - 4.2;
                let jy = ((h >> 4) & 7) as f32 * 1.2 - 4.2;
                let tint = if (h & 8) == 0 {
                    Color::hex(0x5E4E36).alpha(0.036)
                } else {
                    Color::hex(0xFFFFFF).alpha(0.055)
                };
                p.rect(Rect::new(gx + jx, gy + jy, 1.3, 1.3), tint);
                gx += 22.0;
                col_i += 1;
            }
        }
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
    let full_table = drawer_edge.is_none();
    let mut started_os_drag = false;
    ui.column().w_fill().children(|ui| {
        let sizes: Vec<_> = items
            .iter()
            .map(|item| {
                tile_visual_size_for(
                    item,
                    thumbs.get(&item_storage_key(item)).and_then(|v| v.first()),
                    full_table,
                )
            })
            .collect();
        let (grid, needed) = if full_table {
            full_table_grid(ui.available_width(), height, &items, &sizes, snap, board)
        } else {
            stable_grid(ui.available_width(), &items, &sizes, snap, board)
        };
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

    let full_table = drawer_edge.is_none();
    let pointer_abs = ui.pointer();
    let overlay_blocked = board.dragging_key.is_none() && board.overlay_blocks(pointer_abs);
    let prev_rect = board.last_canvas_rect;
    let visible_y = board.scroll_viewport.map(|vp| {
        let y0 = (vp.y - prev_rect.y).max(0.0);
        let y1 = (y0 + vp.h).min(height);
        (y0, y1.max(y0))
    });
    let local_ptr_prev = (!overlay_blocked)
        .then_some(pointer_abs)
        .flatten()
        .map(|(px, py)| (px - prev_rect.x, py - prev_rect.y));

    let mut card_rects: Vec<(String, Rect)> = Vec::with_capacity(items.len());
    let mut anim_rects: Vec<Rect> = Vec::with_capacity(items.len());
    let mut hovered_key: Option<String> = None;
    let mut overlay_resp = None;

    ui.stack().w_fill().h(height).children(|ui| {
        // Compute one ordered set of rectangles for paint, hover and hit testing.
        let bg_radius = if full_table { 0.0 } else { 12.0 };
        let _ = ui.canvas(Sizing::FILL, height).rounded(bg_radius).paint(|p| {
            let (w, h) = p.size();
            if w <= 1.0 || h <= 1.0 {
                return;
            }
            paint_board(p, hovering_os_files, full_table, visible_y);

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
                card_rects.push((key, norm_to_card_rect_in(nx, ny, cw, ch, w, h, full_table)));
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

            let single_photo = has_photo && item.files.len() <= 1;
            let photo_state = PhotoPaintState {
                hovered,
                dragging,
                taken_recently: taken,
                full_table,
                single_photo,
            };

            ui.key(key, |ui| {
                // Native Gaussian ambient drop shadow beneath every full-tabletop artifact
                if full_table {
                    let dark = ui.theme().is_dark();
                    let (shadow_r, radius, fill_col) = if single_photo {
                        (
                            Rect::new(
                                r.x,
                                r.y + FULL_PHOTO_TAPE_TOP,
                                r.w,
                                (r.h - FULL_PHOTO_TAPE_TOP).max(16.0),
                            ),
                            2.5_f32,
                            if dark { Color::hex(0x2F384E) } else { Color::hex(0xFAF8F3) },
                        )
                    } else if has_photo {
                        (
                            r,
                            2.5_f32,
                            if dark { Color::hex(0x2F384E) } else { Color::hex(0xFAF8F3) },
                        )
                    } else {
                        match classify_item_visual(item).0 {
                            TileVisualKind::Note => (
                                r,
                                4.0_f32,
                                if dark { Color::hex(0x342D1B) } else { Color::hex(0xFFE988) },
                            ),
                            TileVisualKind::Pdf | TileVisualKind::Document => {
                                (r, 3.0_f32, Color::hex(0x1646EA))
                            }
                            TileVisualKind::Audio => (r, 11.0_f32, Color::hex(0x282725)),
                            _ => (r, 12.0_f32, ui.theme().surface),
                        }
                    };
                    let (blur, ox, oy, alpha) = if dragging {
                        (34.0_f32, 4.0_f32, 22.0_f32, 0.28_f32)
                    } else if hovered {
                        (28.0, 3.0, 16.0, 0.22)
                    } else {
                        (24.0, 2.0, 12.0, 0.18)
                    };
                    let s_col = if dark {
                        Color::hex(0x000000).alpha(alpha * 1.4)
                    } else {
                        Color::hex(0x2B2010).alpha(alpha)
                    };
                    ui.container(
                        Style::column()
                            .absolute()
                            .left(shadow_r.x)
                            .top(shadow_r.y)
                            .w(shadow_r.w)
                            .h(shadow_r.h)
                            .rounded(radius)
                            .bg(fill_col)
                            .box_shadow(BoxShadow::new(blur, s_col).offset(ox, oy)),
                    )
                    .children(|_| {});
                }
                ui.canvas(Sizing::FILL, height).paint(|p| {
                    let theme = *p.theme();
                    // Draw macOS-style fanned tilted sheets behind multi-file stacks
                    if item.files.len() > 1 {
                        paint_macos_stack_fan(p, r, &theme, item.files.len());
                    }

                    if has_photo {
                        paint_photo_card_chrome(p, r, photo_state, landing_t);
                    } else if full_table {
                        paint_full_non_photo_card(p, item, r, hovered, dragging, landing_t, taken);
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
                    let img_r = photo_image_rect_for(r, hero, full_table, single_photo);
                    let img_rad = if full_table { 1.5 } else { 6.0 };
                    ui.container(
                        Style::column()
                            .absolute()
                            .left(img_r.x)
                            .top(img_r.y)
                            .w(img_r.w)
                            .h(img_r.h)
                            .rounded(img_rad)
                            .overflow_hidden(),
                    )
                    .children(|ui| {
                        ui.image(hero).size(img_r.w, img_r.h);
                    });
                }
                ui.canvas(Sizing::FILL, height).paint(|p| {
                    if has_photo {
                        if single_photo {
                            paint_photo_tape_overlay(p, r, full_table);
                        }
                        paint_photo_card_overlay(p, item, r, photo_state);
                    } else if item.is_local && hovered && !dragging {
                        let dot = remove_dot_rect_for(r, full_table, false);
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
            .rounded(if full_table { 0.0 } else { 12.0 })
            .track_pointer()
            .paint(|p| {
                let (w, h) = p.size();
                if w <= 1.0 || h <= 1.0 {
                    return;
                }
                let theme = *p.theme();

                if hovering_os_files {
                    if !full_table {
                        p.rounded(
                            Rect::new(2.0, 2.0, (w - 4.0).max(0.0), (h - 4.0).max(0.0)),
                            10.0,
                            theme.accent.alpha(0.08),
                        );
                    }
                    // Preview and commit share the exact same `resolved_drop_norm` fallback path.
                    let (vy0, vy1) = visible_y.unwrap_or((0.0, h));
                    let (cx, cy) = board
                        .resolved_drop_norm(pointer_abs)
                        .map_or((w * 0.5, f32::midpoint(vy0, vy1)), |[nx, ny]| {
                            let (cw, ch) = if full_table {
                                (FULL_FILE_W, FULL_FILE_H)
                            } else {
                                (FILE_CARD_W, FILE_CARD_H)
                            };
                            let dr = norm_to_card_rect_in(nx, ny, cw, ch, w, h, full_table);
                            (dr.x + dr.w * 0.5, dr.y + dr.h * 0.5)
                        });
                    p.circle((cx, cy), 28.0, 2.0, theme.accent.alpha(0.75));
                    let lbl = "松手放到这个位置";
                    let lf = Font::ui(11.5).bold();
                    let lw = p.measure(lf, lbl);
                    let pill_w = lw + 18.0;
                    let pill_x = (cx - pill_w * 0.5).clamp(12.0, (w - pill_w - 12.0).max(12.0));
                    let min_y = if full_table { vy0 + FULL_PAD_TOP } else { vy0 + 12.0 };
                    let max_y = if full_table {
                        vy1 - FULL_PAD_BOT - 24.0
                    } else {
                        vy1 - 32.0
                    };
                    let pill_y = (cy + 34.0).clamp(min_y, max_y.max(min_y));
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
                    let py = if full_table {
                        (h - FULL_PAD_BOT - 8.0).max(FULL_PAD_TOP)
                    } else {
                        (h - 28.0).max(6.0)
                    };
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
    board.last_full_table = full_table;
    let local_ptr = pointer_abs.map(|(px, py)| (px - canvas_rect.x, py - canvas_rect.y));

    // Hit-test against the actually painted animated rects so landing/hover motion never
    // allows clicks through a visible foreground card onto cards underneath.
    let hit_index = if overlay_blocked {
        None
    } else {
        local_ptr.and_then(|(lx, ly)| {
            anim_rects
                .iter()
                .enumerate()
                .rev()
                .find(|(_, rect)| point_in_rect(lx, ly, **rect))
                .map(|(i, _)| i)
        })
    };

    if resp.secondary_clicked() {
        board.menu_key = if overlay_blocked {
            None
        } else {
            hit_index.map(|idx| card_rects[idx].0.clone())
        };
    }
    let blocked_secondary = resp.secondary_clicked() && overlay_blocked;
    board.context_menu_open = false;
    if !blocked_secondary
        && let Some(idx) = card_rects
            .iter()
            .position(|(key, _)| Some(key) == board.menu_key.as_ref())
    {
        let (key, rect) = &card_rects[idx];
        let item = items[idx];
        let mut menu_chosen = false;
        let menu_open = ui
            .context_menu(&resp)
            .children(|ui| {
                if item.is_text {
                    if ui.menu_item("复制全文").icon(IconName::Copy).clicked() {
                        menu_chosen = true;
                        ui.copy_text(&item.text);
                        board.taken_at.insert(key.clone(), now);
                    }
                } else {
                    if item.files.len() == 1
                        && (item.source_online || !item.local_paths.is_empty())
                        && ui.menu_item("另存为…").icon(IconName::FolderOpen).clicked()
                    {
                        menu_chosen = true;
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
                        menu_chosen = true;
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
                            menu_chosen = true;
                            commands.push(UiCommand::RevealTablePath(path.into()));
                        }
                        if ui.menu_item("复制本地路径").clicked() {
                            menu_chosen = true;
                            ui.copy_text(item.local_paths.join("\n"));
                        }
                    }
                    if ui.menu_item("复制文件名").icon(IconName::Copy).clicked() {
                        menu_chosen = true;
                        ui.copy_text(item.files.join("\n"));
                    }
                }
                ui.menu_separator();
                if ui.menu_item("置于顶层").icon(IconName::Layers).clicked() {
                    menu_chosen = true;
                    let (x, y) = px_to_norm_in(
                        rect.x,
                        rect.y,
                        rect.w,
                        rect.h,
                        canvas_rect.w,
                        canvas_rect.h,
                        full_table,
                    );
                    board.stage_position(item, [x, y]);
                    commands.push(UiCommand::SetTableItemPosition {
                        key: key.clone(),
                        x,
                        y,
                    });
                }
                if item.is_local && ui.menu_item("从茶几撤回").danger().clicked() {
                    menu_chosen = true;
                    board.pending_withdrawal = Some(PendingWithdrawal {
                        key: key.clone(),
                        circle_id: item.circle_id.clone(),
                        from: item.source.clone(),
                        payload_id: item.id,
                        title: item_display_title(item),
                    });
                    ui.open_dialog(DIALOG_WITHDRAW_ITEM);
                }
            })
            .is_some();
        board.context_menu_open |= menu_open && !menu_chosen;
    }

    if !blocked_secondary
        && board.menu_key.is_none()
        && !board.synced_circle.is_empty()
        && !overlay_blocked
    {
        let mut menu_chosen = false;
        let menu_open = ui
            .context_menu(&resp)
            .children(|ui| {
                if ui.menu_item("重新同步茶几").clicked() {
                    menu_chosen = true;
                    commands.push(UiCommand::SyncTable(board.synced_circle.clone()));
                }
                if !items.is_empty()
                    && ui
                        .menu_item("整理当前茶几")
                        .icon(IconName::Layers)
                        .clicked()
                {
                    menu_chosen = true;
                    commands.push(UiCommand::ClearTableItemPositions {
                        circle_id: board.synced_circle.clone(),
                    });
                }
            })
            .is_some();
        board.context_menu_open |= menu_open && !menu_chosen;
    }
    if board.dragging_key.is_some() {
        ui.set_cursor(CursorIcon::Grabbing);
    } else if resp.hovered() && hit_index.is_some() {
        ui.set_cursor(CursorIcon::Grab);
    }

    let pressed_now = resp.pressed() && (!overlay_blocked || board.dragging_key.is_some());
    if pressed_now && !board.was_pressed {
        board.remove_press_key = None;
        if let (Some((lx, ly)), Some(idx)) = (local_ptr, hit_index) {
            let item = items[idx];
            let (key, base_rect) = &card_rects[idx];
            let painted_rect = anim_rects[idx];

            let single_photo = thumbs.get(key).is_some_and(|v| !v.is_empty()) && item.files.len() <= 1;
            if item.is_local
                && point_in_rect(lx, ly, remove_dot_rect_for(painted_rect, full_table, single_photo))
            {
                // Defer withdrawal confirmation until release inside the same close dot.
                board.remove_press_key = Some(key.clone());
                board.was_pressed = true;
                return false;
            }

            // Wait for release even over the action label so the entire card is draggable.
            // Anchor drag offset and normalized position to `base_rect` so hover/landing lift
            // never shifts saved tabletop coordinates upward.
            board.dragging_key = Some(key.clone());
            board.grab_offset_px = (lx - base_rect.x, ly - base_rect.y);
            board.press_start_px = (lx, ly);
            board.live_norm_pos = px_to_norm_in(
                base_rect.x,
                base_rect.y,
                base_rect.w,
                base_rect.h,
                canvas_rect.w,
                canvas_rect.h,
                full_table,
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
                    px_to_norm_in(nx_px, ny_px, cw, ch, canvas_rect.w, canvas_rect.h, full_table);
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
        && let Some(remove_key) = board.remove_press_key.take()
    {
        if let (Some((lx, ly)), Some(idx)) = (local_ptr, hit_index)
            && let Some(item) = items.get(idx).filter(|it| item_storage_key(it) == remove_key)
            && item.is_local
        {
            let single_photo = thumbs.get(&remove_key).is_some_and(|v| !v.is_empty())
                && item.files.len() <= 1;
            if point_in_rect(
                lx,
                ly,
                remove_dot_rect_for(anim_rects[idx], full_table, single_photo),
            ) {
                board.pending_withdrawal = Some(PendingWithdrawal {
                    key: remove_key,
                    circle_id: item.circle_id.clone(),
                    from: item.source.clone(),
                    payload_id: item.id,
                    title: item_display_title(item),
                });
                ui.open_dialog(DIALOG_WITHDRAW_ITEM);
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

    if let Some(pending) = board.pending_withdrawal.clone() {
        let still_present = items.iter().any(|it| {
            it.is_local
                && it.circle_id == pending.circle_id
                && it.source == pending.from
                && it.id == pending.payload_id
        });
        if still_present {
            let confirmed = ui
                .alert_dialog(
                    DIALOG_WITHDRAW_ITEM,
                    format!("确认从茶几撤回「{}」？", pending.title),
                )
                .description("所有成员都将无法再从茶几查看或下载，已下载的文件不受影响。")
                .cancel("取消")
                .confirm("撤回")
                .danger()
                .confirmed();
            if confirmed {
                board.optimistic_positions.remove(&pending.key);
                commands.push(UiCommand::RemoveTableItem {
                    from: pending.from,
                    circle_id: pending.circle_id,
                    payload_id: pending.payload_id,
                });
                *feedback_out = Some(format!("已从茶几撤回「{}」", pending.title));
                board.pending_withdrawal = None;
            } else if !ui.is_dialog_open(DIALOG_WITHDRAW_ITEM) {
                board.pending_withdrawal = None;
            }
        } else {
            board.pending_withdrawal = None;
            ui.close_dialog(DIALOG_WITHDRAW_ITEM);
        }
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
    let withdraw_blocked =
        ui.is_dialog_open(DIALOG_WITHDRAW_ITEM) || state.board.pending_withdrawal.is_some();
    let menu_open_now = state.circle_menu_open || state.board.context_menu_open;
    let overlay_blocked = withdraw_blocked || menu_open_now;
    let drop_pos = (state.frame == DrawerFrame::Expanded && window_ready_for_expand)
        .then(|| state.board.resolved_drop_norm(ui.pointer()))
        .flatten();
    let dropped_files: Vec<String> = ui
        .dropped_files()
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let dropped = !dropped_files.is_empty() || ui.dropped_text().is_some();
    let hovering_raw = ui.files_hovering() || ui.text_hovering();
    let valid_target = state.accepts_drop(hovering_raw, dropped, overlay_blocked);
    let show_drop_ready = hovering_raw && !dropped && valid_target;
    let show_drop_blocked = hovering_raw && !dropped && !valid_target;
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
    if let Some(delay) = state.evaluate_auto_collapse(
        now,
        pointer_inside || menu_open_now,
        hovering_drop,
    ) {
        if delay.is_zero() {
            ui.request_repaint();
        } else {
            ui.request_repaint_after(delay);
        }
    }

    // Phase 1: Compact Edge Peek Pill
    if !state.expanded && state.anim_t <= 0.002 {
        state.circle_menu_open = false;
        state.board.context_menu_open = false;
        render_collapsed_peek_handle(ui, snap, state);
        return;
    }

    // Phase 2: Smooth sliding/unfurling motion shell
    if state.anim_t < 0.96 || !window_ready_for_expand {
        state.circle_menu_open = false;
        state.board.context_menu_open = false;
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

    let shell_bg = if theme.is_dark() {
        theme.surface
    } else {
        Color::hex(0xFAF8F3)
    };
    let shell_border = if show_drop_ready {
        theme.accent
    } else if show_drop_blocked {
        theme.warning
    } else if theme.is_dark() {
        theme.border_strong
    } else {
        Color::hex(0xDCD5C6)
    };
    let foot_ink = if theme.is_dark() {
        theme.muted_foreground
    } else {
        Color::hex(0x665F54)
    };
    let mut panel = ui.column().w_fill().h_fill().p(4);
    if let Some(color) = state.top_drop_background() {
        panel = panel.bg(color);
    }
    panel.children(|ui| {
        ui.column()
            .w_fill()
            .h_fill()
            .p(10)
            .gap(8)
            .bg(shell_bg)
            .border(1, shell_border)
            .rounded(18)
            .shadow(20, 8, Color::hex(0x281F10).alpha(0.16))
            .children(|ui| {
                // Warm C-scheme compact header bar matching the main tabletop subhead
                ui.row()
                    .w_fill()
                    .px(4)
                    .items_center()
                    .justify_between()
                    .gap(6)
                    .children(|ui| {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::Coffee)
                                .size(16)
                                .text_color(brand_ink(&theme));
                            if snap.circles.len() > 1 {
                                let short_name = if target_name.chars().count() > 14 {
                                    let head: String = target_name.chars().take(13).collect();
                                    format!("{head}…")
                                } else {
                                    target_name.clone()
                                };
                                let trigger = ui
                                    .button(&short_name)
                                    .ghost()
                                    .small()
                                    .icon_end(IconName::ChevronDown)
                                    .tooltip(&target_name)
                                    .response();
                                let mut chosen = false;
                                let menu_open = ui
                                    .dropdown_menu(&trigger)
                                    .children(|ui| {
                                        for c in &snap.circles {
                                            ui.key(&c.circle_id, |ui| {
                                                let active = c.circle_id == target_cid;
                                                let label = if state.unread.contains(&c.circle_id) {
                                                    format!("{} · 未读", c.name)
                                                } else {
                                                    c.name.clone()
                                                };
                                                let mut item = ui.menu_item(&label);
                                                if active {
                                                    item = item
                                                        .icon(IconName::Check)
                                                        .aria_description("当前已选中");
                                                }
                                                if item.clicked() {
                                                    chosen = true;
                                                    if !active {
                                                        state.circle_id.clone_from(&c.circle_id);
                                                    }
                                                }
                                            });
                                        }
                                    })
                                    .is_some();
                                state.circle_menu_open = menu_open && !chosen;
                            } else {
                                state.circle_menu_open = false;
                                ui.text(&target_name).font_semibold().w(140).truncate();
                            }
                        });
                        ui.row().gap(4).items_center().children(|ui| {
                            if snap
                                .shared_table_items
                                .iter()
                                .any(|it| it.circle_id == target_cid)
                                && ui
                                    .button("整理")
                                    .icon(IconName::Modules)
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
                    show_drop_ready,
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

                // Minimal warm footer utility strip with cobalt capsule primary button
                ui.row()
                    .w_fill()
                    .px(4)
                    .items_center()
                    .justify_between()
                    .gap(6)
                    .children(|ui| {
                        let status_msg = if unbezel_platform::os_outbound_drag_active() {
                            "松开即可保存到目标位置"
                        } else if show_drop_blocked {
                            if overlay_blocked {
                                "请先关闭菜单，再重新拖入"
                            } else {
                                "目标已变化，请重新拖入"
                            }
                        } else if show_drop_ready || (state.os_drag_active && !overlay_blocked) {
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
                            .text_color(if show_drop_blocked {
                                if theme.is_dark() {
                                    theme.warning
                                } else {
                                    Color::hex(0xB45309)
                                }
                            } else if state.last_drop_feedback.is_some() {
                                brand_ink(&theme)
                            } else {
                                foot_ink
                            })
                            .aria_role(cpui::accesskit::Role::Status)
                            .aria_label(status_msg)
                            .truncate()
                            .w(Sizing::FILL);

                        if active_circle.is_some() {
                            let pill_theme = Theme {
                                radius: 16.0,
                                ..theme
                            };
                            ui.with_theme(pill_theme, |ui| {
                                if ui
                                    .button("放文件")
                                    .icon(IconName::Plus)
                                    .primary()
                                    .small()
                                    .clicked()
                                {
                                    state.pinned = true;
                                    state.auto_collapse_at = None;
                                    commands.push(UiCommand::PickTableFiles {
                                        circle_id: target_cid.clone(),
                                        note: None,
                                        pick_folder: false,
                                    });
                                }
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
        assert!(!drawer.accepts_drop(false, true, false));
        drawer.circle_id = "family".into();
        assert!(drawer.accepts_drop(true, false, false));
        drawer.circle_id = "work".into();
        assert!(!drawer.accepts_drop(true, false, false));
        assert!(!drawer.accepts_drop(false, true, false));
        assert!(drawer.accepts_drop(false, true, false));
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

    #[test]
    fn full_table_photo_rect_stays_below_tape_and_above_caption_with_exact_aspect() {
        let landscape = Bitmap::from_rgba(320, 200, vec![255; 320 * 200 * 4]).unwrap();
        let item = SharedTableItemInfo {
            files: vec!["Capri.jpg".into()],
            ..Default::default()
        };
        let (cw, ch) = tile_visual_size_for(&item, Some(&landscape), true);
        let card = Rect::new(40.0, 80.0, cw, ch);
        let img = photo_image_rect_for(card, &landscape, true, true);
        assert!(img.x >= card.x + FULL_PHOTO_MAT_SIDE - 0.5);
        assert!(img.x + img.w <= card.x + card.w - FULL_PHOTO_MAT_SIDE + 0.5);
        assert!(img.y >= card.y + FULL_PHOTO_TAPE_TOP + FULL_PHOTO_MAT_SIDE - 0.5);
        assert!(img.y + img.h <= card.y + card.h - FULL_PHOTO_CAPTION_H + 0.5);
        let orig_ratio = 320.0_f32 / 200.0_f32;
        let drawn_ratio = img.w / img.h;
        assert!(
            (drawn_ratio - orig_ratio).abs() < 0.02,
            "full-table Polaroid distorted photo ratio: {drawn_ratio} vs {orig_ratio}"
        );
    }

    #[test]
    fn full_table_grid_clears_floating_subhead_and_bottom_dock() {
        let items = [
            SharedTableItemInfo { id: 1, files: vec!["a.jpg".into()], ..Default::default() },
            SharedTableItemInfo { id: 2, is_text: true, text: "周六去海边".into(), ..Default::default() },
            SharedTableItemInfo { id: 3, files: vec!["guide.pdf".into()], ..Default::default() },
            SharedTableItemInfo { id: 4, files: vec!["wave.wav".into()], ..Default::default() },
            SharedTableItemInfo { id: 5, files: vec!["pack.zip".into()], ..Default::default() },
        ];
        let refs: Vec<&SharedTableItemInfo> = items.iter().collect();
        let sizes: Vec<(f32, f32)> = refs
            .iter()
            .map(|it| tile_visual_size_for(it, None, true))
            .collect();
        let snap = AppSnapshot::default();
        let board = CoffeeTableBoardState::default();

        for (w, h) in [(1180.0_f32, 680.0_f32), (920.0, 520.0)] {
            let (rects, needed) = full_table_grid(w, h, &refs, &sizes, &snap, &board);
            assert_eq!(rects.len(), items.len());
            assert!(needed >= h);
            for r in rects {
                assert!(r.x >= FULL_PAD_X - 1.0 && r.x + r.w <= w - FULL_PAD_X + 1.0);
                assert!(
                    r.y >= FULL_PAD_TOP - 0.5,
                    "card overlaps floating subhead at {w}x{h}: {r:?}"
                );
                assert!(
                    r.y + r.h <= needed - FULL_PAD_BOT + 1.0,
                    "card overlaps floating dock clearance at {w}x{h}: {r:?} vs needed={needed}"
                );
            }
        }
    }

    #[test]
    fn full_table_wrap_lines_preserves_time_and_ascii_tokens() {
        struct Probe(Vec<String>);
        impl cpui::App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.canvas(300.0, 200.0).paint(|p| {
                    self.0 = wrap_lines(
                        p,
                        Font::ui(16.0),
                        "周六去海边！\n早上 7:30 出发\n记得带相机",
                        168.0,
                        4,
                    );
                });
            }
        }
        let mut probe = Probe(Vec::new());
        let mut ctx = cpui::Context::new(Theme::light());
        let mut surface = cpui::Offscreen::new(320.0, 220.0, 1.0).unwrap();
        ctx.frame(&mut surface, &mut probe);
        assert_eq!(probe.0.len(), 3);
        assert!(
            probe.0[1].contains("7:30"),
            "time token 7:30 must stay intact on line 2: {:?}",
            probe.0
        );
    }

    #[test]
    fn floating_overlay_blocks_clicks_and_hover_on_underlying_tabletop_cards() {
        struct BoardHarness {
            snap: AppSnapshot,
            board: CoffeeTableBoardState,
            thumbs: HashMap<String, Vec<Bitmap>>,
            tx: tokio::sync::mpsc::UnboundedSender<UiCommand>,
            cmds: Vec<UiCommand>,
            blocker: Option<Rect>,
        }
        impl cpui::App for BoardHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let mut fb = None;
                let _ = render_coffee_table_canvas(
                    ui,
                    &self.snap,
                    "home",
                    520.0,
                    false,
                    None,
                    &self.thumbs,
                    &mut self.board,
                    &self.tx,
                    &mut self.cmds,
                    &mut fb,
                );
                self.board.begin_overlays();
                if let Some(r) = self.blocker {
                    self.board.block_overlay(r);
                }
            }
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut snap = AppSnapshot::default();
        snap.shared_table_items.push(SharedTableItemInfo {
            id: 9,
            circle_id: "home".into(),
            source: "peer".into(),
            owner_label: "小满".into(),
            is_local: false,
            source_online: true,
            files: vec!["海岸旅行手册.pdf".into()],
            ..Default::default()
        });
        snap.table_item_positions
            .insert("peer:9".into(), [0.0, 0.0]);
        let mut app = BoardHarness {
            snap,
            board: CoffeeTableBoardState::default(),
            thumbs: HashMap::new(),
            tx,
            cmds: Vec::new(),
            blocker: Some(Rect::new(0.0, 0.0, 320.0, 360.0)),
        };
        let mut ctx = cpui::Context::new(Theme::light());
        let mut surface = cpui::Offscreen::new(920.0, 520.0, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);
        // Click directly inside the card's area while it is covered by a floating overlay.
        let target = (FULL_PAD_X + 60.0, FULL_PAD_TOP + 60.0);
        for down in [false, true, false] {
            ctx.input.pointer = Some(target);
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
            if !down {
                assert!(
                    app.board.hovered_key.is_none(),
                    "overlay must suppress underlying hover"
                );
            }
        }
        assert!(
            !app.cmds
                .iter()
                .any(|c| matches!(c, UiCommand::TakeTableItem { .. })),
            "clicking inside a floating overlay must never take an underlying card"
        );
        // Removing the overlay lets the same click take the remote card.
        app.blocker = None;
        ctx.input.pointer = Some(target);
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        ctx.frame(&mut surface, &mut app);
        for down in [true, false] {
            ctx.input.pointer = Some(target);
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
        }
        assert!(
            app.cmds
                .iter()
                .any(|c| matches!(c, UiCommand::TakeTableItem { payload_id: 9, .. })),
            "clicking the uncovered card should take it normally"
        );
    }

    #[test]
    fn withdrawal_requires_release_and_explicit_confirmation() {
        use cpui::accesskit::Role;

        struct WithdrawHarness {
            snap: AppSnapshot,
            board: CoffeeTableBoardState,
            thumbs: HashMap<String, Vec<Bitmap>>,
            tx: tokio::sync::mpsc::UnboundedSender<UiCommand>,
            cmds: Vec<UiCommand>,
        }
        impl cpui::App for WithdrawHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let mut fb = None;
                let _ = render_coffee_table_canvas(
                    ui,
                    &self.snap,
                    "home",
                    520.0,
                    false,
                    None,
                    &self.thumbs,
                    &mut self.board,
                    &self.tx,
                    &mut self.cmds,
                    &mut fb,
                );
            }
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut snap = AppSnapshot::default();
        let item = SharedTableItemInfo {
            id: 42,
            circle_id: "home".into(),
            source: "local-mac".into(),
            owner_label: "我".into(),
            is_local: true,
            source_online: true,
            files: vec!["notes.pdf".into()],
            ..Default::default()
        };
        snap.table_item_positions
            .insert(item_storage_key(&item), [0.0, 0.0]);
        snap.shared_table_items.push(item);

        let mut app = WithdrawHarness {
            snap,
            board: CoffeeTableBoardState::default(),
            thumbs: HashMap::new(),
            tx,
            cmds: Vec::new(),
        };
        let mut ctx = cpui::Context::new(Theme::light());
        let mut surface = cpui::Offscreen::new(920.0, 520.0, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);
        std::thread::sleep(Duration::from_millis(280));
        ctx.frame(&mut surface, &mut app);

        let card = norm_to_card_rect_in(0.0, 0.0, FULL_BOOK_W, FULL_BOOK_H, 920.0, 520.0, true);
        let dot = remove_dot_rect_for(Rect::new(card.x, card.y - 2.5, card.w, card.h), true, false);
        let dot_pt = (dot.x + dot.w * 0.5, dot.y + dot.h * 0.5);

        // Hover then press the close dot: must NOT send RemoveTableItem on press.
        ctx.input.pointer = Some(dot_pt);
        ctx.frame(&mut surface, &mut app);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut surface, &mut app);
        assert!(app.cmds.is_empty(), "press on close dot must never immediately withdraw");

        // Release inside close dot: opens confirmation dialog, still no RemoveTableItem.
        ctx.input.pressed = false;
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut surface, &mut app);
        ctx.input.released = false;
        ctx.frame(&mut surface, &mut app);
        assert!(app.cmds.is_empty(), "release on close dot must wait for confirmation");
        assert!(app.board.pending_withdrawal.is_some());

        // Click the explicit "撤回" confirmation button in the alert dialog.
        let confirm_bounds = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::Button && n.label() == Some("撤回"))
            .and_then(|(_, n)| n.bounds())
            .expect("withdrawal confirmation dialog must show a 撤回 button");
        let confirm_pt = (
            f64::midpoint(confirm_bounds.x0, confirm_bounds.x1) as f32,
            f64::midpoint(confirm_bounds.y0, confirm_bounds.y1) as f32,
        );
        for down in [true, false] {
            ctx.input.pointer = Some(confirm_pt);
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
        }
        assert!(
            app.cmds.iter().any(|c| matches!(
                c,
                UiCommand::RemoveTableItem {
                    circle_id,
                    from,
                    payload_id: 42
                } if circle_id == "home" && from == "local-mac"
            )),
            "confirming withdrawal dialog must emit RemoveTableItem for the bound item"
        );
    }

    #[test]
    fn right_click_over_overlay_clears_stale_card_menu() {
        struct MenuHarness {
            snap: AppSnapshot,
            board: CoffeeTableBoardState,
            thumbs: HashMap<String, Vec<Bitmap>>,
            tx: tokio::sync::mpsc::UnboundedSender<UiCommand>,
            cmds: Vec<UiCommand>,
            blocker: Rect,
        }
        impl cpui::App for MenuHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let mut fb = None;
                let _ = render_coffee_table_canvas(
                    ui,
                    &self.snap,
                    "home",
                    520.0,
                    false,
                    None,
                    &self.thumbs,
                    &mut self.board,
                    &self.tx,
                    &mut self.cmds,
                    &mut fb,
                );
                self.board.begin_overlays();
                self.board.block_overlay(self.blocker);
            }
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut snap = AppSnapshot::default();
        let item = SharedTableItemInfo {
            id: 7,
            circle_id: "home".into(),
            source: "peer".into(),
            is_local: false,
            source_online: true,
            files: vec!["a.pdf".into()],
            ..Default::default()
        };
        let key = item_storage_key(&item);
        snap.table_item_positions.insert(key.clone(), [0.5, 0.0]);
        snap.shared_table_items.push(item);

        let mut app = MenuHarness {
            snap,
            board: CoffeeTableBoardState::default(),
            thumbs: HashMap::new(),
            tx,
            cmds: Vec::new(),
            blocker: Rect::new(0.0, 0.0, 260.0, 220.0),
        };
        app.board.menu_key = Some(key);
        let mut ctx = cpui::Context::new(Theme::light());
        let mut surface = cpui::Offscreen::new(920.0, 520.0, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);

        // Right-click inside the floating overlay while `menu_key` still holds an earlier card.
        ctx.input.pointer = Some((80.0, 80.0));
        ctx.input.secondary = true;
        ctx.frame(&mut surface, &mut app);
        ctx.input.secondary = false;
        ctx.frame(&mut surface, &mut app);

        assert!(
            app.board.menu_key.is_none(),
            "right-clicking over a floating overlay must clear stale card menu_key"
        );
        let has_card_menu_item = ctx
            .accessibility()
            .nodes
            .iter()
            .any(|(_, n)| n.label() == Some("下载到本机") || n.label() == Some("重新同步茶几"));
        assert!(
            !has_card_menu_item,
            "right-clicking over a floating overlay must not open card or board context menus"
        );
    }

    #[test]
    fn wrap_lines_splits_oversized_tokens_and_slotted_portraits_do_not_overlap() {
        struct WrapProbe(Vec<String>, f32);
        impl cpui::App for WrapProbe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.canvas(300.0, 200.0).paint(|p| {
                    let f = Font::ui(16.0);
                    self.0 = wrap_lines(
                        p,
                        f,
                        "https://example.com/very/long/unbroken/path/document.pdf",
                        168.0,
                        4,
                    );
                    self.1 = self
                        .0
                        .iter()
                        .map(|l| p.measure(f, l))
                        .fold(0.0_f32, f32::max);
                });
            }
        }
        let mut probe = WrapProbe(Vec::new(), 0.0);
        let mut ctx = cpui::Context::new(Theme::light());
        let mut surface = cpui::Offscreen::new(320.0, 220.0, 1.0).unwrap();
        ctx.frame(&mut surface, &mut probe);
        assert!(probe.0.len() >= 2, "oversized URL should wrap onto multiple lines");
        assert!(
            probe.1 <= 168.5,
            "wrapped lines must never overflow max_w (got {})",
            probe.1
        );

        let portrait = Bitmap::from_rgba(120, 200, vec![255; 120 * 200 * 4]).unwrap();
        let items: Vec<SharedTableItemInfo> = (0..6u32)
            .map(|slot| SharedTableItemInfo {
                id: u64::from(slot) + 1,
                slot: Some(slot),
                files: vec![format!("p{slot}.jpg")],
                ..Default::default()
            })
            .collect();
        let refs: Vec<&SharedTableItemInfo> = items.iter().collect();
        let sizes: Vec<(f32, f32)> = refs
            .iter()
            .map(|it| tile_visual_size_for(it, Some(&portrait), true))
            .collect();
        let (rects, _) = full_table_grid(
            1180.0,
            780.0,
            &refs,
            &sizes,
            &AppSnapshot::default(),
            &CoffeeTableBoardState::default(),
        );
        for (i, a) in rects.iter().enumerate() {
            for b in &rects[..i] {
                let disjoint = a.x + a.w <= b.x
                    || b.x + b.w <= a.x
                    || a.y + a.h <= b.y
                    || b.y + b.h <= a.y;
                assert!(disjoint, "slotted portrait Polaroids overlapped: {a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn drawer_blocks_file_and_text_drops_during_withdrawal_dialog() {
        use cpui::accesskit::Role;

        let mut app = drawer_test_app();
        app.drawer.open_expanded_pinned(Edge::Top, "home");
        app.drawer.anim_t = 1.0;
        let item = SharedTableItemInfo {
            id: 55,
            circle_id: "home".into(),
            source: "local".into(),
            is_local: true,
            source_online: true,
            files: vec!["a.txt".into()],
            ..Default::default()
        };
        let key = item_storage_key(&item);
        app.snap.table_item_positions.insert(key, [0.0, 0.0]);
        app.snap.shared_table_items.push(item);

        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let (_, _, w, h) = drawer_window_bounds(Edge::Top, None, DrawerFrame::Expanded);
        let mut surface = cpui::Offscreen::new(w, h, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);
        std::thread::sleep(Duration::from_millis(280));
        ctx.frame(&mut surface, &mut app);

        // Open the real withdrawal confirmation dialog via the card's red close dot.
        let canvas = app.drawer.board.last_canvas_rect;
        let card = norm_to_card_rect(0.0, 0.0, FILE_CARD_W, FILE_CARD_H, canvas.w, canvas.h);
        let dot = remove_dot_rect_for(Rect::new(card.x, card.y - 2.5, card.w, card.h), false, false);
        let dot_pt = (canvas.x + dot.x + dot.w * 0.5, canvas.y + dot.y + dot.h * 0.5);
        for down in [false, true, false] {
            ctx.input.pointer = Some(dot_pt);
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
        }
        ctx.frame(&mut surface, &mut app);
        assert!(
            ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.role() == Role::Button && n.label() == Some("撤回")),
            "withdrawal confirmation dialog must be open in the drawer"
        );

        // Dropping files or text while the confirmation dialog is open must be blocked.
        ctx.input.file_hover = true;
        ctx.frame(&mut surface, &mut app);
        ctx.input.file_hover = false;
        ctx.input.dropped.push(std::path::PathBuf::from("/tmp/secret.pdf"));
        ctx.frame(&mut surface, &mut app);
        ctx.input.dropped.clear();
        ctx.input.dropped_text = Some("secret text".into());
        ctx.frame(&mut surface, &mut app);

        assert!(
            !app.commands.iter().any(|c| matches!(
                c,
                UiCommand::PublishTableFiles { .. } | UiCommand::PublishTableText { .. }
            )),
            "drawer must never publish files or text while withdrawal confirmation is open"
        );
    }

    #[test]
    fn resolved_drop_norm_respects_scroll_viewport_and_matches_fallback() {
        let board = CoffeeTableBoardState {
            last_canvas_rect: Rect::new(0.0, -240.0, 920.0, 1200.0),
            last_full_table: true,
            scroll_viewport: Some(Rect::new(0.0, 60.0, 920.0, 480.0)),
            ..CoffeeTableBoardState::default()
        };

        // Pointer inside visible viewport resolves directly to that scrolled spot.
        let inside = board
            .resolved_drop_norm(Some((460.0, 300.0)))
            .expect("in-viewport drop must resolve");
        let inside_rect =
            norm_to_card_rect_in(inside[0], inside[1], FULL_FILE_W, FULL_FILE_H, 920.0, 1200.0, true);
        let inside_win_y = inside_rect.y + inside_rect.h * 0.5 + board.last_canvas_rect.y;
        assert!(
            (inside_win_y - 300.0).abs() < 2.0,
            "in-viewport drop should center near y=300 (got {inside_win_y})"
        );

        // Pointer above viewport (over top header) or below viewport (over status bar)
        // must NOT target offscreen canvas; it must match the visible viewport fallback (`None`).
        let fallback = board
            .resolved_drop_norm(None)
            .expect("fallback drop must resolve to visible viewport center");
        assert_eq!(board.pointer_to_drop_norm(Some((460.0, 20.0))), None);
        assert_eq!(board.pointer_to_drop_norm(Some((460.0, 590.0))), None);
        assert_eq!(board.resolved_drop_norm(Some((460.0, 20.0))), Some(fallback));
        assert_eq!(board.resolved_drop_norm(Some((460.0, 590.0))), Some(fallback));
        let fb_rect = norm_to_card_rect_in(
            fallback[0],
            fallback[1],
            FULL_FILE_W,
            FULL_FILE_H,
            920.0,
            1200.0,
            true,
        );
        let fb_win_y = fb_rect.y + fb_rect.h * 0.5 + board.last_canvas_rect.y;
        assert!(
            (60.0..=540.0).contains(&fb_win_y),
            "fallback drop center must lie inside visible viewport (got {fb_win_y})"
        );
    }

    #[test]
    fn sticky_note_falls_back_to_text_when_preview_empty() {
        let note = SharedTableItemInfo {
            is_text: true,
            preview: String::new(),
            text: "周六 7:30 出发".into(),
            ..Default::default()
        };
        assert_eq!(item_display_title(&note), "周六 7:30 出发");
        assert_eq!(classify_item_visual(&note).0, TileVisualKind::Note);

        let link = SharedTableItemInfo {
            is_text: true,
            preview: "   ".into(),
            text: "https://unbezel.example/table".into(),
            ..Default::default()
        };
        assert_eq!(item_display_title(&link), "https://unbezel.example/table");
        assert_eq!(classify_item_visual(&link).0, TileVisualKind::Link);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn drawer_circle_menu_blocks_drops_and_switches_circle() {
        use cpui::accesskit::Role;

        struct DrawerMenuApp {
            snap: AppSnapshot,
            thumbs: HashMap<String, Vec<Bitmap>>,
            drawer: TableDrawerState,
            tx: tokio::sync::mpsc::UnboundedSender<UiCommand>,
            commands: Vec<UiCommand>,
        }
        impl cpui::App for DrawerMenuApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let mut open_full = false;
                let mut close = false;
                render_table_drawer(
                    ui,
                    &self.snap,
                    &self.thumbs,
                    &mut self.drawer,
                    &self.tx,
                    &mut self.commands,
                    &mut open_full,
                    &mut close,
                );
            }
        }

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut snap = AppSnapshot {
            table_drawer_mode: DrawerMode::Always,
            ..Default::default()
        };
        snap.circles = vec![
            crate::state::CircleInfo {
                circle_id: "tea:home".into(),
                name: "我家".into(),
                party: Some("me".into()),
                ..Default::default()
            },
            crate::state::CircleInfo {
                circle_id: "tea:studio".into(),
                name: "设计组".into(),
                party: Some("me".into()),
                ..Default::default()
            },
        ];
        let mut drawer = TableDrawerState::default();
        drawer.open_expanded_pinned(Edge::Top, "tea:home");
        drawer.anim_t = 1.0;

        let mut app = DrawerMenuApp {
            snap,
            thumbs: HashMap::new(),
            drawer,
            tx,
            commands: Vec::new(),
        };
        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let (_, _, w, h) = drawer_window_bounds(Edge::Top, None, DrawerFrame::Expanded);
        let mut surface = cpui::Offscreen::new(w, h, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);
        std::thread::sleep(Duration::from_millis(280));
        ctx.frame(&mut surface, &mut app);

        // Open the C-style circle switcher dropdown
        let trigger = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::Button && n.label() == Some("我家"))
            .and_then(|(_, n)| n.bounds())
            .expect("circle switcher trigger must exist");
        let pt = (
            f64::midpoint(trigger.x0, trigger.x1) as f32,
            f64::midpoint(trigger.y0, trigger.y1) as f32,
        );
        for down in [false, true, false] {
            ctx.input.pointer = Some(pt);
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
        }
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.frame(&mut surface, &mut app);
        assert!(app.drawer.circle_menu_open, "dropdown menu must track open state");
        // Verify active circle exposes explicit accessibility selection description
        let active_desc = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::MenuItem && n.label() == Some("我家"))
            .and_then(|(_, n)| n.description().map(str::to_owned));
        assert_eq!(
            active_desc.as_deref(),
            Some("当前已选中"),
            "active circle menu item must announce current selection to assistive tech"
        );

        // External file drop while the dropdown menu is open must be blocked
        ctx.input.file_hover = true;
        ctx.frame(&mut surface, &mut app);
        ctx.input.file_hover = false;
        ctx.input.dropped.push(std::path::PathBuf::from("/tmp/blocked.pdf"));
        ctx.frame(&mut surface, &mut app);
        ctx.input.dropped.clear();
        assert!(
            !app.commands.iter().any(|c| matches!(
                c,
                UiCommand::PublishTableFiles { .. } | UiCommand::PublishTableText { .. }
            )),
            "file drop while circle dropdown is open must not publish"
        );

        // Selecting 「设计组」 switches active circle cleanly and closes the menu
        let item_rect = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("设计组"))
            .and_then(|(_, n)| n.bounds())
            .expect("second circle menu item must be visible");
        let ipt = (
            f64::midpoint(item_rect.x0, item_rect.x1) as f32,
            f64::midpoint(item_rect.y0, item_rect.y1) as f32,
        );
        for down in [false, true, false] {
            ctx.input.pointer = Some(ipt);
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
        }
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.frame(&mut surface, &mut app);
        assert_eq!(app.drawer.circle_id, "tea:studio");
        assert!(!app.drawer.circle_menu_open);

        // Dropping a file after closing the menu publishes to the newly selected circle
        ctx.input.file_hover = true;
        ctx.frame(&mut surface, &mut app);
        ctx.input.file_hover = false;
        ctx.input.dropped.push(std::path::PathBuf::from("/tmp/allowed.pdf"));
        ctx.frame(&mut surface, &mut app);
        ctx.input.dropped.clear();
        assert!(
            app.commands.iter().any(|c| matches!(
                c,
                UiCommand::PublishTableFiles { circle_id, .. } if circle_id == "tea:studio"
            )),
            "file drop after closing circle dropdown must publish to the selected circle"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn drawer_drag_stays_blocked_when_circle_expires_and_pauses_unpinned_collapse() {
        use cpui::accesskit::Role;

        struct DrawerApp {
            snap: AppSnapshot,
            thumbs: HashMap<String, Vec<Bitmap>>,
            drawer: TableDrawerState,
            tx: tokio::sync::mpsc::UnboundedSender<UiCommand>,
            commands: Vec<UiCommand>,
        }
        impl cpui::App for DrawerApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let mut open_full = false;
                let mut close = false;
                render_table_drawer(
                    ui,
                    &self.snap,
                    &self.thumbs,
                    &mut self.drawer,
                    &self.tx,
                    &mut self.commands,
                    &mut open_full,
                    &mut close,
                );
            }
        }

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let make_circles = || {
            vec![
                crate::state::CircleInfo {
                    circle_id: "tea:a".into(),
                    name: "茶几 A".into(),
                    party: Some("me".into()),
                    ..Default::default()
                },
                crate::state::CircleInfo {
                    circle_id: "tea:b".into(),
                    name: "茶几 B".into(),
                    party: Some("me".into()),
                    ..Default::default()
                },
                crate::state::CircleInfo {
                    circle_id: "tea:c".into(),
                    name: "茶几 C".into(),
                    party: Some("me".into()),
                    ..Default::default()
                },
            ]
        };

        // 1. Unpinned drawer: open circle menu pauses auto-collapse when pointer leaves,
        //    blocked hover shows honest warning, and expiring A mid-drag never retargets onto B.
        for is_text_drop in [false, true] {
            let mut snap = AppSnapshot {
                table_drawer_mode: DrawerMode::Always,
                circles: make_circles(),
                ..Default::default()
            };
            snap.circles.truncate(2);
            let drawer = TableDrawerState {
                edge: Edge::Top,
                circle_id: "tea:a".into(),
                expanded: true,
                pinned: false,
                anim_t: 1.0,
                pointer_entered_expanded: true,
                expanded_at: Instant::now()
                    .checked_sub(Duration::from_secs(2))
                    .unwrap_or_else(Instant::now),
                ..Default::default()
            };

            let mut app = DrawerApp {
                snap,
                thumbs: HashMap::new(),
                drawer,
                tx: tx.clone(),
                commands: Vec::new(),
            };
            let mut ctx = cpui::Context::new(crate::unbezel_theme());
            let (_, _, w, h) = drawer_window_bounds(Edge::Top, None, DrawerFrame::Expanded);
            let mut surface = cpui::Offscreen::new(w, h, 1.0).unwrap();
            ctx.input.pointer = Some((w * 0.5, h * 0.5));
            ctx.frame(&mut surface, &mut app);
            std::thread::sleep(Duration::from_millis(280));
            ctx.frame(&mut surface, &mut app);

            // Open circle dropdown on A
            let trigger = ctx
                .accessibility()
                .nodes
                .iter()
                .find(|(_, n)| n.role() == Role::Button && n.label() == Some("茶几 A"))
                .and_then(|(_, n)| n.bounds())
                .expect("trigger must exist");
            let pt = (
                f64::midpoint(trigger.x0, trigger.x1) as f32,
                f64::midpoint(trigger.y0, trigger.y1) as f32,
            );
            for down in [false, true, false] {
                ctx.input.pointer = Some(pt);
                ctx.input.pressed = down && !ctx.input.down;
                ctx.input.released = !down && ctx.input.down;
                ctx.input.down = down;
                ctx.frame(&mut surface, &mut app);
            }
            ctx.input.pressed = false;
            ctx.input.released = false;
            ctx.frame(&mut surface, &mut app);
            assert!(app.drawer.circle_menu_open);

            // Leaving the unpinned drawer while dropdown is open must NOT auto-collapse
            ctx.input.pointer = None;
            ctx.frame(&mut surface, &mut app);
            assert!(
                app.drawer.auto_collapse_at.is_none() && app.drawer.expanded,
                "open circle dropdown must pause unpinned auto-collapse"
            );

            // Hover drag starts while dropdown is open -> shows blocked footer hint, never "松开文件即可分享"
            if is_text_drop {
                ctx.input.text_hover = true;
            } else {
                ctx.input.file_hover = true;
            }
            ctx.frame(&mut surface, &mut app);
            let a11y = ctx.accessibility();
            let labels: Vec<&str> = a11y.nodes.iter().filter_map(|(_, n)| n.label()).collect();
            assert!(
                labels.iter().any(|l| l.contains("请先关闭菜单")),
                "blocked hover must warn user instead of promising share: {labels:?}"
            );
            assert!(
                !labels.iter().any(|l| l.contains("松开文件即可分享")),
                "blocked hover must not promise share"
            );

            // Circle A expires mid-drag, leaving only B (dropdown disappears!)
            app.snap.circles.retain(|c| c.circle_id == "tea:b");
            ctx.frame(&mut surface, &mut app);
            assert_eq!(app.drawer.circle_id, "tea:b");

            // Drop completes -> MUST stay blocked and never publish onto B
            ctx.input.file_hover = false;
            ctx.input.text_hover = false;
            if is_text_drop {
                ctx.input.dropped_text = Some("leaked note".into());
            } else {
                ctx.input.dropped.push(std::path::PathBuf::from("/tmp/leaked.pdf"));
            }
            ctx.frame(&mut surface, &mut app);
            ctx.input.dropped.clear();
            ctx.input.dropped_text = None;
            assert!(
                !app.commands.iter().any(|c| matches!(
                    c,
                    UiCommand::PublishTableFiles { .. } | UiCommand::PublishTableText { .. }
                )),
                "expiring A mid-drag (is_text={is_text_drop}) must never publish onto B"
            );

            // Now with dropdown gone and pointer still outside, unpinned drawer resumes collapse countdown
            ctx.input.pointer = None;
            ctx.frame(&mut surface, &mut app);
            assert!(
                app.drawer.auto_collapse_at.is_some(),
                "auto-collapse countdown must resume once menu is gone"
            );
        }

        // 2. Context menu open in drawer blocks drops & pauses collapse, and keyed circle menu
        //    prevents accidental selection of C when B disappears between press and release.
        let mut snap = AppSnapshot {
            table_drawer_mode: DrawerMode::Always,
            circles: make_circles(),
            ..Default::default()
        };
        let mut drawer = TableDrawerState::default();
        drawer.open_expanded_pinned(Edge::Top, "tea:a");
        drawer.anim_t = 1.0;
        let mut app = DrawerApp {
            snap: snap.clone(),
            thumbs: HashMap::new(),
            drawer,
            tx: tx.clone(),
            commands: Vec::new(),
        };
        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let (_, _, w, h) = drawer_window_bounds(Edge::Top, None, DrawerFrame::Expanded);
        let mut surface = cpui::Offscreen::new(w, h, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);
        std::thread::sleep(Duration::from_millis(280));
        ctx.frame(&mut surface, &mut app);

        // Right-click empty tabletop in drawer to open context menu
        let canvas = app.drawer.board.last_canvas_rect;
        let empty_pt = (canvas.x + canvas.w * 0.5, canvas.y + canvas.h * 0.5);
        ctx.input.pointer = Some(empty_pt);
        ctx.input.secondary = true;
        ctx.frame(&mut surface, &mut app);
        ctx.input.secondary = false;
        ctx.frame(&mut surface, &mut app);
        assert!(
            app.drawer.board.context_menu_open,
            "drawer canvas context menu must track open state"
        );
        ctx.input.file_hover = true;
        ctx.frame(&mut surface, &mut app);
        ctx.input.file_hover = false;
        ctx.input.dropped.push(std::path::PathBuf::from("/tmp/ctx-blocked.pdf"));
        ctx.frame(&mut surface, &mut app);
        ctx.input.dropped.clear();
        assert!(
            !app.commands
                .iter()
                .any(|c| matches!(c, UiCommand::PublishTableFiles { .. })),
            "open context menu in drawer must block external file drop"
        );

        // Close context menu via Escape, then test keyed circle menu stability when B disappears mid-click
        ctx.input.keys.push(cpui::Key::Escape);
        ctx.frame(&mut surface, &mut app);
        ctx.input.keys.clear();
        ctx.frame(&mut surface, &mut app);

        let trigger = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.role() == Role::Button && n.label() == Some("茶几 A"))
            .and_then(|(_, n)| n.bounds())
            .expect("trigger must exist");
        let tpt = (
            f64::midpoint(trigger.x0, trigger.x1) as f32,
            f64::midpoint(trigger.y0, trigger.y1) as f32,
        );
        for down in [false, true, false] {
            ctx.input.pointer = Some(tpt);
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
        }
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.frame(&mut surface, &mut app);

        let b_rect = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("茶几 B"))
            .and_then(|(_, n)| n.bounds())
            .expect("circle B menu item must exist");
        let bpt = (
            f64::midpoint(b_rect.x0, b_rect.x1) as f32,
            f64::midpoint(b_rect.y0, b_rect.y1) as f32,
        );
        // Press down on B
        ctx.input.pointer = Some(bpt);
        ctx.input.pressed = false;
        ctx.input.down = false;
        ctx.frame(&mut surface, &mut app);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut surface, &mut app);
        ctx.input.pressed = false;

        // Snapshot removes B before mouse release (C shifts into B's visual slot!)
        snap.circles.retain(|c| c.circle_id != "tea:b");
        app.snap = snap;
        ctx.frame(&mut surface, &mut app);

        // Release at the same point -> keyed item ID must NOT activate C!
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut surface, &mut app);
        ctx.input.released = false;
        ctx.frame(&mut surface, &mut app);
        assert_eq!(
            app.drawer.circle_id, "tea:a",
            "removing circle B between press and release must not accidentally select C"
        );
    }
}
