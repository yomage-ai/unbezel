//! Borderless Slide-In Full-Display Viewport & Edge-Preheat Glow Bar for Stage 2 ("虚拟滑屏").
//!
//! Design highlights (aligned with `DESIGN.md` & `table_drawer.rs` / `control_banner.rs`):
//! - Borderless always-on-top transparent full-monitor window (`unbezel_slide_viewport`) that
//!   slides a remote peer's live 0-RTT USP stream smoothly onto the local display in 220 ms
//!   (`ease_out_cubic`) and slides back in 190 ms (`ease_out_cubic`).
//! - True dual-pane `[Local Snapshot | Remote Stream]` macOS-Spaces-style synchronized translation
//!   when a fast local monitor snapshot bitmap is provided, gracefully falling back to a crisp
//!   single-pane remote slide-in with soft edge drop shadow and `#284EF5` cobalt seam sheen.
//! - Pure full-screen `#0F131C` stage with `HiDPI` aspect-preserving fit, automatically framing
//!   portrait mobile screens inside a sleek rounded phone card over a subtly dimmed translucent
//!   backdrop instead of black letterbox bars.
//! - Auto-hiding top-center floating light `rounded(14)` capsule HUD revealed on top-center
//!   hotzone approach, reusing shared controls (`控制 / 仅看`, audio mute, compact telemetry +
//!   quality/diagnostics popover, floating IME input pill, platform hotkeys + relative lock) from
//!   `remote_viewer.rs` alongside one-click **「切为窗口」** seamless stream handoff and
//!   **「返回本机」** (`Esc × 2`).
//! - Separate click-through `unbezel_slide_edge_glow` window rendering a subtle 4 px cobalt
//!   edge-preheat glow bar (`progress: 0.0..=1.0`) while pushing against a `SlideScreen` edge.

use std::sync::Arc;
use std::time::{Duration, Instant};

use cpui::{
    Bitmap, Color, ColorStop, GradientShape, IconName, Key, Options, Painter, Rect, Sizing, Style,
    Theme, Ui, Window,
};
use unbezel_proto::Edge;

use crate::a_card_shadow;
use crate::backend::{UiCommand, UiTarget, UspUiCursor, UspUiFrame};
use crate::remote_viewer::{
    PHONE_NAV_BAR_HEIGHT, RemoteViewerState, STAGE_BACKDROP_HEX, UspStreamStatus,
    build_display_options, handle_remote_file_drop, phone_target_aspect,
    render_audio_toggle_button, render_control_mode_segmented, render_floating_ime_pill,
    render_hotkeys_menu_button, render_ime_toggle_button, render_phone_nav_bar,
    render_remote_frame_stage, render_stage_top_banners, render_telemetry_quality_popover,
    sync_remote_window_keyboard_passthrough, target_monitors_for,
};
use crate::state::AppSnapshot;

/// Slide-in motion duration for full-display desktop slide (DESIGN.md: 220 ms expand baseline).
pub(crate) const SLIDE_IN_SECS: f32 = 0.22;
/// Slide-out motion duration for full-display desktop slide (DESIGN.md: 190 ms collapse baseline).
pub(crate) const SLIDE_OUT_SECS: f32 = 0.19;
/// Snappier slide-in / slide-out motion durations for compact Phone Drawer sheets.
pub(crate) const PHONE_DRAWER_SLIDE_IN_SECS: f32 = 0.13;
pub(crate) const PHONE_DRAWER_SLIDE_OUT_SECS: f32 = 0.12;
/// How long a collapsed Phone Drawer keeps its USP stream warm in the background for 0ms re-open.
pub(crate) const PHONE_DRAWER_KEEP_WARM_MS: u64 = 20_000;
/// Smooth HUD capsule reveal/hide duration (DESIGN.md: 150 ms interaction baseline).
const HUD_REVEAL_SECS: f32 = 0.15;
/// Grace delay before auto-hiding the top-center HUD capsule once pointer leaves its zone.
const HUD_AUTO_HIDE_GRACE: Duration = Duration::from_millis(550);
/// Double-Esc window inside the viewport for local quick return.
const DOUBLE_ESC_WINDOW: Duration = Duration::from_millis(450);
/// Thickness of the transparent edge-preheat glow strip window (4 px core + 8 px soft aura).
const EDGE_GLOW_STRIP_THICKNESS: f32 = 12.0;
/// Core width/height of the glowing cobalt edge bar (logical px).
const EDGE_GLOW_CORE_PX: f32 = 4.0;
/// Height of the top-center floating HUD capsule.
const HUD_CAPSULE_H: f32 = 46.0;
/// Top inset of the revealed floating HUD capsule.
const HUD_CAPSULE_TOP: f32 = 12.0;
/// Distance from the return edge (`edge.opposite()`) within which dwell accumulates (logical px).
const RETURN_EDGE_BAND_PX: f32 = 3.0;
/// Inward travel required away from `edge.opposite()` before return-edge exit arms (anti-bounce).
const RETURN_EDGE_ARM_INWARD_PX: f32 = 24.0;
/// Dwell duration at `edge.opposite()` required to smoothly slide back to local (matches core 110 ms).
const RETURN_EDGE_DWELL: Duration = Duration::from_millis(110);
/// Compact Phone Drawer light top bar height (logical px).
pub(crate) const PHONE_DRAWER_HEADER_H: f32 = 42.0;
/// Soft shadow breathing inset around the floating Phone Drawer card inside its transparent window.
const PHONE_DRAWER_SHADOW_PAD: f32 = 6.0;
/// Minimum Phone Drawer window width so top bar + 7-button Android nav bar never clip.
const PHONE_DRAWER_MIN_W: f32 = 368.0;
/// Top safe margin for side-docked Phone Drawers (clears macOS menu bar cleanly).
const PHONE_DRAWER_TOP_INSET: f32 = 32.0;
/// Edge margin for non-docked Phone Drawer sides.
const PHONE_DRAWER_EDGE_INSET: f32 = 12.0;
/// Forgiving halo around the Phone Drawer window when checking OS global pointer containment.
#[cfg(not(test))]
const PHONE_DRAWER_POINTER_HALO: f32 = 14.0;
/// Grace window after sliding out before auto-collapsing if the cursor hasn't entered the drawer yet.
pub(crate) const PHONE_DRAWER_ENTER_GRACE: Duration = Duration::from_millis(650);
/// Dwell delay after pointer leaves an unpinned Phone Drawer before smoothly sliding back closed.
pub(crate) const PHONE_DRAWER_LEAVE_GRACE: Duration = Duration::from_millis(380);

/// Visual presentation of the borderless slide-in viewport:
/// - `FullDisplay`: full-monitor macOS-Spaces-style slide for desktop peers (`macOS` / `Windows`).
/// - `PhoneDrawer`: compact, edge-docked floating sheet for mobile peers (`Android` / `iOS`),
///   leaving ~75% of the host monitor free and auto-collapsing when unpinned and hovered away.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SlidePresentation {
    #[default]
    FullDisplay,
    PhoneDrawer,
}

pub(crate) fn slide_viewport_window() -> Window {
    Window::named("unbezel_slide_viewport")
}

pub(crate) fn edge_glow_window() -> Window {
    Window::named("unbezel_slide_edge_glow")
}

/// Window creation options for the borderless slide-in viewport (`FullDisplay` or `PhoneDrawer`).
pub(crate) fn slide_viewport_window_options(
    bounds: Rect,
    presentation: SlidePresentation,
) -> Options {
    let (title, min_w, min_h) = match presentation {
        SlidePresentation::FullDisplay => ("Unbezel 虚拟滑屏", 640.0, 400.0),
        SlidePresentation::PhoneDrawer => ("Unbezel 手机小窗", 320.0, 420.0),
    };
    let w = bounds.w.max(min_w);
    let h = bounds.h.max(min_h);
    crate::desktop_window(title)
        .size(w, h)
        .position(bounds.x, bounds.y)
        .decorations(false)
        .always_on_top(true)
        .transparent(true)
        .resizable(false)
        .focused(true)
        .skip_taskbar(true)
}

/// Computes the exact edge-docked window rect for a compact Phone Drawer on `monitor_bounds`,
/// preserving the phone's live aspect ratio (both portrait and rotated landscape) and anchoring
/// smoothly along `edge` at `anchor_frac` (`0.0..=1.0`).
///
/// The docked side stays flush with `monitor_bounds`'s `edge` so a cursor nudged ~20 px inward by
/// `DeskEngine` always lands directly inside the drawer.
pub(crate) fn compute_phone_drawer_window_bounds(
    edge: Edge,
    monitor_bounds: Rect,
    phone_aspect: f32,
    anchor_frac: f32,
) -> Rect {
    let mon_w = monitor_bounds.w.max(640.0);
    let mon_h = monitor_bounds.h.max(480.0);
    let aspect = if phone_aspect.is_finite() {
        phone_aspect.clamp(0.42, 2.2)
    } else {
        0.46
    };
    let anchor = if anchor_frac.is_finite() {
        anchor_frac.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let chrome_h = PHONE_DRAWER_HEADER_H + PHONE_NAV_BAR_HEIGHT + 2.0;
    let pad2 = PHONE_DRAWER_SHADOW_PAD * 2.0;

    let (win_w, win_h) = if aspect < 1.0 {
        let max_h = (mon_h - PHONE_DRAWER_TOP_INSET - PHONE_DRAWER_EDGE_INSET).clamp(460.0, 820.0);
        let avail_stage_h = (max_h - chrome_h - pad2).max(280.0);
        let target_stage_w = (avail_stage_h * aspect).clamp(PHONE_DRAWER_MIN_W - pad2, 420.0);
        let stage_h = (target_stage_w / aspect).min(avail_stage_h).max(280.0);
        let w = (target_stage_w + pad2)
            .min((mon_w - 24.0).max(320.0))
            .max(PHONE_DRAWER_MIN_W.min(mon_w - 24.0));
        let h = (stage_h + chrome_h + pad2)
            .min((mon_h - PHONE_DRAWER_TOP_INSET - PHONE_DRAWER_EDGE_INSET).max(420.0))
            .max(460.0_f32.min(mon_h - 44.0));
        (w.round(), h.round())
    } else {
        let max_w = (mon_w * 0.56).clamp(520.0, 760.0).min((mon_w - 24.0).max(440.0));
        let max_stage_h = (mon_h - chrome_h - pad2 - PHONE_DRAWER_TOP_INSET - PHONE_DRAWER_EDGE_INSET)
            .max(220.0);
        let avail_stage_w = (max_w - pad2).max(360.0);
        let stage_h = (avail_stage_w / aspect).clamp(220.0, max_stage_h);
        let stage_w = (stage_h * aspect).min(avail_stage_w).max(360.0);
        let w = (stage_w + pad2).min((mon_w - 24.0).max(360.0));
        let h = (stage_h + chrome_h + pad2).min((mon_h - 44.0).max(320.0));
        (w.round(), h.round())
    };

    match edge {
        Edge::Right => {
            let x = monitor_bounds.x + mon_w - win_w;
            let min_y = monitor_bounds.y + PHONE_DRAWER_TOP_INSET;
            let max_y = (monitor_bounds.y + mon_h - win_h - PHONE_DRAWER_EDGE_INSET).max(min_y);
            let y = (monitor_bounds.y + mon_h * anchor - win_h * 0.5).clamp(min_y, max_y);
            Rect::new(x.round(), y.round(), win_w, win_h)
        }
        Edge::Left => {
            let x = monitor_bounds.x;
            let min_y = monitor_bounds.y + PHONE_DRAWER_TOP_INSET;
            let max_y = (monitor_bounds.y + mon_h - win_h - PHONE_DRAWER_EDGE_INSET).max(min_y);
            let y = (monitor_bounds.y + mon_h * anchor - win_h * 0.5).clamp(min_y, max_y);
            Rect::new(x.round(), y.round(), win_w, win_h)
        }
        Edge::Top => {
            let min_x = monitor_bounds.x + PHONE_DRAWER_EDGE_INSET;
            let max_x = (monitor_bounds.x + mon_w - win_w - PHONE_DRAWER_EDGE_INSET).max(min_x);
            let x = (monitor_bounds.x + mon_w * anchor - win_w * 0.5).clamp(min_x, max_x);
            let y = monitor_bounds.y;
            Rect::new(x.round(), y.round(), win_w, win_h)
        }
        Edge::Bottom => {
            let min_x = monitor_bounds.x + PHONE_DRAWER_EDGE_INSET;
            let max_x = (monitor_bounds.x + mon_w - win_w - PHONE_DRAWER_EDGE_INSET).max(min_x);
            let x = (monitor_bounds.x + mon_w * anchor - win_w * 0.5).clamp(min_x, max_x);
            let y = monitor_bounds.y + mon_h - win_h;
            Rect::new(x.round(), y.round(), win_w, win_h)
        }
    }
}

/// Computes the 220 ms slide-in / 190 ms slide-out translation offset `(dx, dy)` for a floating
/// Phone Drawer card inside its transparent `win_w × win_h` window.
pub(crate) fn compute_phone_drawer_slide_offset(
    edge: Edge,
    win_w: f32,
    win_h: f32,
    anim_t: f32,
) -> (f32, f32) {
    let eased = ease_out_cubic(anim_t.clamp(0.0, 1.0));
    let hidden = 1.0 - eased;
    match edge {
        Edge::Right => (hidden * win_w, 0.0),
        Edge::Left => (-hidden * win_w, 0.0),
        Edge::Top => (0.0, -hidden * win_h),
        Edge::Bottom => (0.0, hidden * win_h),
    }
}

/// Computes the exact thin screen-edge strip rect for the edge-preheat glow window.
pub(crate) fn compute_edge_glow_window_bounds(edge: Edge, monitor_bounds: Rect) -> Rect {
    let w = monitor_bounds.w.max(640.0);
    let h = monitor_bounds.h.max(400.0);
    let t = EDGE_GLOW_STRIP_THICKNESS;
    match edge {
        Edge::Left => Rect::new(monitor_bounds.x, monitor_bounds.y, t, h),
        Edge::Right => Rect::new(monitor_bounds.x + w - t, monitor_bounds.y, t, h),
        Edge::Top => Rect::new(monitor_bounds.x, monitor_bounds.y, w, t),
        Edge::Bottom => Rect::new(monitor_bounds.x, monitor_bounds.y + h - t, w, t),
    }
}

/// Window creation options for the click-through edge-preheat glow bar.
pub(crate) fn edge_glow_window_options(edge: Edge, monitor_bounds: Rect) -> Options {
    let r = compute_edge_glow_window_bounds(edge, monitor_bounds);
    crate::desktop_window("Unbezel 边缘预热")
        .size(r.w, r.h)
        .position(r.x, r.y)
        .decorations(false)
        .always_on_top(true)
        .transparent(true)
        .click_through(true)
        .resizable(false)
        .focused(false)
        .skip_taskbar(true)
}

pub(crate) fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

/// Lifecycle phase of the slide-in full-display viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SlidePhase {
    #[default]
    Hidden,
    SlidingIn,
    Active,
    SlidingOut,
}

/// Synchronized dual-pane translation geometry for a given `Edge`, viewport size, and progress `anim_t`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SlidePaneLayout {
    pub(crate) eased: f32,
    pub(crate) local_rect: Rect,
    pub(crate) remote_rect: Rect,
    pub(crate) seam_rect: Rect,
    pub(crate) seam_alpha: f32,
}

/// Computes macOS-Spaces-style synchronized translation rects for `[Local Snapshot | Remote Stream]`
/// across all four edges (`Left`, `Right`, `Top`, `Bottom`).
///
/// - `anim_t = 0.0`: local screen covers `(0, 0, w, h)` and remote screen waits just outside `edge`.
/// - `anim_t = 1.0`: remote screen covers `(0, 0, w, h)` and local snapshot has slid off the opposite edge.
pub(crate) fn compute_slide_pane_layout(
    edge: Edge,
    win_w: f32,
    win_h: f32,
    anim_t: f32,
) -> SlidePaneLayout {
    let eased = ease_out_cubic(anim_t.clamp(0.0, 1.0));
    let w = win_w.max(1.0);
    let h = win_h.max(1.0);
    let seam_thick = 18.0;
    let seam_alpha = (4.0 * eased * (1.0 - eased)).clamp(0.0, 1.0);

    match edge {
        Edge::Right => {
            let remote_x = (1.0 - eased) * w;
            let local_x = -eased * w;
            SlidePaneLayout {
                eased,
                local_rect: Rect::new(local_x, 0.0, w, h),
                remote_rect: Rect::new(remote_x, 0.0, w, h),
                seam_rect: Rect::new(remote_x - seam_thick * 0.5, 0.0, seam_thick, h),
                seam_alpha,
            }
        }
        Edge::Left => {
            let remote_x = -(1.0 - eased) * w;
            let local_x = eased * w;
            SlidePaneLayout {
                eased,
                local_rect: Rect::new(local_x, 0.0, w, h),
                remote_rect: Rect::new(remote_x, 0.0, w, h),
                seam_rect: Rect::new(remote_x + w - seam_thick * 0.5, 0.0, seam_thick, h),
                seam_alpha,
            }
        }
        Edge::Top => {
            let remote_y = -(1.0 - eased) * h;
            let local_y = eased * h;
            SlidePaneLayout {
                eased,
                local_rect: Rect::new(0.0, local_y, w, h),
                remote_rect: Rect::new(0.0, remote_y, w, h),
                seam_rect: Rect::new(0.0, remote_y + h - seam_thick * 0.5, w, seam_thick),
                seam_alpha,
            }
        }
        Edge::Bottom => {
            let remote_y = (1.0 - eased) * h;
            let local_y = -eased * h;
            SlidePaneLayout {
                eased,
                local_rect: Rect::new(0.0, local_y, w, h),
                remote_rect: Rect::new(0.0, remote_y, w, h),
                seam_rect: Rect::new(0.0, remote_y - seam_thick * 0.5, w, seam_thick),
                seam_alpha,
            }
        }
    }
}

/// Returns whether the pointer is inside the top-center HUD reveal / keep-alive hotzone.
pub(crate) fn pointer_in_hud_hotzone(
    pointer: Option<(f32, f32)>,
    win_w: f32,
    hud_revealed: bool,
) -> bool {
    let Some((px, py)) = pointer else {
        return false;
    };
    let center_x = win_w * 0.5;
    let half_w = if hud_revealed {
        (win_w * 0.45).clamp(260.0, 480.0)
    } else {
        (win_w * 0.35).clamp(180.0, 380.0)
    };
    let max_y = if hud_revealed {
        HUD_CAPSULE_TOP + HUD_CAPSULE_H + 22.0
    } else {
        18.0
    };
    py >= 0.0 && py <= max_y && (px - center_x).abs() <= half_w
}

/// Actions emitted by `render_slide_viewport_window` for `main.rs` window lifecycle orchestration.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SlideViewportActions {
    /// Slide-out finished (or target disconnected while hidden); `main.rs` should close the window.
    pub(crate) close_viewport: bool,
    /// User clicked **「切为窗口」**; `main.rs` should call `slide.handoff_to_viewer(&mut self.viewer)`
    /// and open/focus `viewer_window()` without reconnecting the live USP stream.
    pub(crate) handoff_to_window: bool,
    /// User explicitly requested **「返回本机」** (`Esc × 2` or HUD button).
    pub(crate) return_to_local: bool,
}

/// State for the borderless Edge Slide-In Viewport (`FullDisplay` or `PhoneDrawer`).
#[derive(Debug)]
pub(crate) struct SlideViewportState {
    pub(crate) phase: SlidePhase,
    pub(crate) presentation: SlidePresentation,
    pub(crate) target: Option<UiTarget>,
    pub(crate) edge: Edge,
    pub(crate) monitor_bounds: Rect,
    pub(crate) monitor_index: usize,
    pub(crate) phone_pinned: bool,
    pub(crate) drawer_anchor_frac: f32,
    pub(crate) drawer_aspect: f32,
    pub(crate) drawer_window_bounds: Rect,
    pub(crate) drawer_opened_at: Option<Instant>,
    pub(crate) drawer_pointer_seen: bool,
    pub(crate) drawer_leave_since: Option<Instant>,
    pub(crate) anim_t: f32,
    pub(crate) last_frame_at: Instant,
    pub(crate) local_snapshot: Option<Bitmap>,
    pub(crate) hud_revealed: bool,
    pub(crate) hud_reveal_t: f32,
    pub(crate) hud_hide_at: Option<Instant>,
    pub(crate) popover_open: bool,
    pub(crate) ime_open: bool,
    pub(crate) hotkeys_open: bool,
    pub(crate) esc_last_pressed_at: Option<Instant>,
    pub(crate) return_edge_armed: bool,
    pub(crate) return_edge_dwell_since: Option<Instant>,
    pub(crate) placed: bool,
    pub(crate) viewer: RemoteViewerState,
}

impl Default for SlideViewportState {
    fn default() -> Self {
        let monitor_bounds = Rect::new(0.0, 0.0, 1440.0, 900.0);
        Self {
            phase: SlidePhase::Hidden,
            presentation: SlidePresentation::FullDisplay,
            target: None,
            edge: Edge::Right,
            monitor_bounds,
            monitor_index: 0,
            phone_pinned: false,
            drawer_anchor_frac: 0.5,
            drawer_aspect: 0.46,
            drawer_window_bounds: compute_phone_drawer_window_bounds(
                Edge::Right,
                monitor_bounds,
                0.46,
                0.5,
            ),
            drawer_opened_at: None,
            drawer_pointer_seen: false,
            drawer_leave_since: None,
            anim_t: 0.0,
            last_frame_at: Instant::now(),
            local_snapshot: None,
            hud_revealed: false,
            hud_reveal_t: 0.0,
            hud_hide_at: None,
            popover_open: false,
            ime_open: false,
            hotkeys_open: false,
            esc_last_pressed_at: None,
            return_edge_armed: false,
            return_edge_dwell_since: None,
            placed: false,
            viewer: RemoteViewerState::default(),
        }
    }
}

impl SlideViewportState {
    pub(crate) fn is_visible(&self) -> bool {
        self.phase != SlidePhase::Hidden
    }

    /// Active OS window bounds for the current presentation (`drawer_window_bounds` for
    /// `PhoneDrawer`, full `monitor_bounds` for `FullDisplay`).
    pub(crate) fn window_bounds(&self) -> Rect {
        match self.presentation {
            SlidePresentation::FullDisplay => self.monitor_bounds,
            SlidePresentation::PhoneDrawer => self.drawer_window_bounds,
        }
    }

    /// Configures whether the upcoming slide-in renders as a full-monitor viewport or a compact
    /// edge-docked Phone Drawer, recalculating drawer bounds immediately.
    pub(crate) fn configure_presentation(
        &mut self,
        presentation: SlidePresentation,
        phone_aspect: f32,
        anchor_frac: f32,
        now: Instant,
    ) {
        if self.presentation != presentation {
            self.placed = false;
        }
        self.presentation = presentation;
        self.phone_pinned = false;
        self.drawer_opened_at = Some(now);
        self.drawer_pointer_seen = false;
        self.drawer_leave_since = None;
        if presentation == SlidePresentation::PhoneDrawer {
            self.drawer_aspect = if phone_aspect.is_finite() {
                phone_aspect.clamp(0.42, 2.2)
            } else {
                0.46
            };
            self.drawer_anchor_frac = if anchor_frac.is_finite() {
                anchor_frac.clamp(0.0, 1.0)
            } else {
                0.5
            };
            self.drawer_window_bounds = compute_phone_drawer_window_bounds(
                self.edge,
                self.monitor_bounds,
                self.drawer_aspect,
                self.drawer_anchor_frac,
            );
            self.local_snapshot = None;
            self.placed = false;
        }
    }

    pub(crate) fn active_peer_id(&self) -> Option<&str> {
        if !self.is_visible() {
            return None;
        }
        match &self.target {
            Some(UiTarget::Peer(id)) => Some(id.as_str()),
            _ => None,
        }
    }

    /// Peer ID of a hidden keep-warm USP stream parked after Phone Drawer auto-collapse.
    pub(crate) fn parked_peer_id(&self) -> Option<&str> {
        if self.is_visible() || !self.viewer.is_usp_active() {
            return None;
        }
        match &self.target {
            Some(UiTarget::Peer(id)) => Some(id.as_str()),
            _ => None,
        }
    }

    /// Attaches to the hub-initiated 0-RTT pre-warmed USP stream (`USP_PREWARM_REQUEST_ID`) while
    /// pushing against a `SlideScreen` edge (`EdgeApproach` `progress >= 0.25`) without issuing a
    /// duplicate `StartUspStream` command.
    pub(crate) fn attach_hub_prewarm(
        &mut self,
        target: UiTarget,
        edge: Edge,
        monitor_bounds: Rect,
        monitor_index: usize,
    ) -> Vec<UiCommand> {
        if self.phase != SlidePhase::Hidden {
            return Vec::new();
        }
        self.edge = edge;
        self.monitor_bounds = monitor_bounds;
        self.monitor_index = monitor_index;
        let mut cmds = Vec::new();
        if self.target.as_ref() != Some(&target) {
            cmds.extend(self.viewer.release_all_control_now());
            self.viewer.target = Some(target.clone());
            self.viewer.display_index = 0;
            self.viewer.control_enabled = matches!(target, UiTarget::Peer(_));
            self.viewer.auto_stream_pending = false;
            self.viewer.clear_frame_state();
            self.viewer.stream_status = UspStreamStatus::Idle;
            self.viewer.active_stream_session_id = None;
            self.target = Some(target);
        }
        if !self.viewer.is_usp_active() {
            self.viewer.active_stream_request_id = unbezel_runtime::USP_PREWARM_REQUEST_ID;
            self.viewer.active_stream_session_id = None;
            self.viewer.stream_status = UspStreamStatus::Starting;
            self.viewer.last_error = None;
            self.viewer.auto_stream_pending = false;
        }
        cmds
    }

    /// Starts the 220 ms slide-in animation onto `monitor_bounds` from `edge` for `target`,
    /// adopting either an already-active stream (pre-warmed or handed off from the standalone
    /// viewer) or the hub-initiated `USP_PREWARM_REQUEST_ID` stream without sending a duplicate
    /// `StartUspStream` command.
    pub(crate) fn begin_slide_in_with_hub_stream(
        &mut self,
        target: UiTarget,
        edge: Edge,
        monitor_bounds: Rect,
        monitor_index: usize,
        now: Instant,
    ) -> Vec<UiCommand> {
        let mut cmds = Vec::new();
        let same_target = self.target.as_ref() == Some(&target);
        if !same_target {
            cmds.extend(self.viewer.release_all_control_now());
            self.viewer.target = Some(target.clone());
            self.viewer.display_index = 0;
            self.viewer.control_enabled = matches!(target, UiTarget::Peer(_));
            self.viewer.auto_stream_pending = false;
            self.viewer.clear_frame_state();
            self.viewer.stream_status = UspStreamStatus::Idle;
            self.viewer.active_stream_session_id = None;
            self.target = Some(target);
        }
        if !self.viewer.is_usp_active() {
            self.viewer.active_stream_request_id = unbezel_runtime::USP_PREWARM_REQUEST_ID;
            self.viewer.active_stream_session_id = None;
            self.viewer.stream_status = UspStreamStatus::Starting;
            self.viewer.last_error = None;
            self.viewer.auto_stream_pending = false;
        }
        self.edge = edge;
        self.monitor_bounds = monitor_bounds;
        self.monitor_index = monitor_index;
        self.last_frame_at = now;
        if self.phase == SlidePhase::Hidden {
            self.anim_t = 0.0;
            self.placed = false;
        }
        self.phase = SlidePhase::SlidingIn;
        self.hud_revealed = false;
        self.hud_reveal_t = 0.0;
        self.hud_hide_at = None;
        self.popover_open = false;
        self.hotkeys_open = false;
        self.ime_open = false;
        self.viewer.ime_open = false;
        self.viewer.bottom_input_focused = false;
        self.esc_last_pressed_at = None;
        self.return_edge_armed = false;
        self.return_edge_dwell_since = None;
        self.drawer_opened_at = Some(now);
        self.drawer_pointer_seen = false;
        self.drawer_leave_since = None;
        if self.presentation == SlidePresentation::PhoneDrawer {
            self.drawer_window_bounds = compute_phone_drawer_window_bounds(
                edge,
                monitor_bounds,
                self.drawer_aspect,
                self.drawer_anchor_frac,
            );
            self.local_snapshot = None;
        }
        cmds
    }

    /// Starts the 220 ms slide-in animation onto `monitor_bounds` from `edge` for `target`,
    /// explicitly starting a UI-initiated USP stream when not already streaming (used by tests).
    #[cfg(test)]
    pub(crate) fn begin_slide_in(
        &mut self,
        target: UiTarget,
        edge: Edge,
        monitor_bounds: Rect,
        monitor_index: usize,
        now: Instant,
    ) -> Vec<UiCommand> {
        let mut cmds = Vec::new();
        let same_target = self.target.as_ref() == Some(&target);
        if !same_target {
            if let Some(stop_cmd) = self.viewer.select_target(target.clone()) {
                cmds.push(stop_cmd);
            }
            cmds.extend(self.viewer.take_pending_control_release());
            self.target = Some(target);
        }
        if !self.viewer.is_usp_active() && let Some(start_cmd) = self.viewer.start_stream() {
            cmds.push(start_cmd);
        }
        self.edge = edge;
        self.monitor_bounds = monitor_bounds;
        self.monitor_index = monitor_index;
        self.last_frame_at = now;
        if self.phase == SlidePhase::Hidden {
            self.anim_t = 0.0;
            self.placed = false;
        }
        self.phase = SlidePhase::SlidingIn;
        self.hud_revealed = false;
        self.hud_reveal_t = 0.0;
        self.hud_hide_at = None;
        self.popover_open = false;
        self.hotkeys_open = false;
        self.ime_open = false;
        self.viewer.ime_open = false;
        self.viewer.bottom_input_focused = false;
        self.esc_last_pressed_at = None;
        self.return_edge_armed = false;
        self.return_edge_dwell_since = None;
        self.drawer_opened_at = Some(now);
        self.drawer_pointer_seen = false;
        self.drawer_leave_since = None;
        if self.presentation == SlidePresentation::PhoneDrawer {
            self.drawer_window_bounds = compute_phone_drawer_window_bounds(
                edge,
                monitor_bounds,
                self.drawer_aspect,
                self.drawer_anchor_frac,
            );
            self.local_snapshot = None;
        }
        cmds
    }

    /// Attaches a zero-copy RGBA8 local desktop snapshot for dual-pane synchronized translation.
    pub(crate) fn set_local_snapshot(
        &mut self,
        width: u32,
        height: u32,
        rgba: Arc<[u8]>,
    ) -> bool {
        let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
        if width == 0 || height == 0 || rgba.len() != expected {
            return false;
        }
        if let Some(bmp) = Bitmap::from_rgba(width, height, rgba) {
            self.local_snapshot = Some(bmp);
            true
        } else {
            false
        }
    }

    /// Starts the 190 ms slide-out animation back to the local desktop and immediately releases all
    /// held remote mouse/keyboard inputs.
    pub(crate) fn begin_slide_out(&mut self, now: Instant) -> Vec<UiCommand> {
        let cmds = self.viewer.release_all_control_now();
        self.hud_revealed = false;
        self.hud_hide_at = None;
        self.popover_open = false;
        self.hotkeys_open = false;
        self.ime_open = false;
        self.viewer.ime_open = false;
        self.viewer.bottom_input_focused = false;
        self.esc_last_pressed_at = None;
        self.return_edge_armed = false;
        self.return_edge_dwell_since = None;
        self.drawer_leave_since = None;
        if self.phase != SlidePhase::Hidden {
            self.phase = SlidePhase::SlidingOut;
            self.last_frame_at = now;
        }
        cmds
    }

    /// Seamlessly hands off the live USP stream session, decoded frame, and hardware cursor cache
    /// to a standalone `RemoteViewerState` window without stopping or reconnecting the stream.
    pub(crate) fn handoff_to_viewer(&mut self, dst: &mut RemoteViewerState) -> Vec<UiCommand> {
        let was_phone_drawer = self.presentation == SlidePresentation::PhoneDrawer;
        let cmds = self.viewer.handoff_stream_to(dst);
        if was_phone_drawer {
            dst.always_on_top = true;
            dst.last_window_is_phone = Some(true);
        }
        self.phase = SlidePhase::Hidden;
        self.presentation = SlidePresentation::FullDisplay;
        self.target = None;
        self.phone_pinned = false;
        self.drawer_opened_at = None;
        self.drawer_pointer_seen = false;
        self.drawer_leave_since = None;
        self.anim_t = 0.0;
        self.local_snapshot = None;
        self.hud_revealed = false;
        self.hud_reveal_t = 0.0;
        self.hud_hide_at = None;
        self.popover_open = false;
        self.ime_open = false;
        self.hotkeys_open = false;
        self.esc_last_pressed_at = None;
        self.return_edge_armed = false;
        self.return_edge_dwell_since = None;
        self.placed = false;
        cmds
    }

    /// Hides a collapsed Phone Drawer while keeping its USP live stream & latest decoded frame
    /// warm in standby for [`PHONE_DRAWER_KEEP_WARM_MS`] so re-approaching the edge opens in 0 ms.
    pub(crate) fn park_hidden_keep_warm(&mut self) -> Vec<UiCommand> {
        let mut cmds = self.viewer.release_all_control_now();
        if let Some(session_id) = self.viewer.active_stream_session_id {
            cmds.push(UiCommand::ParkSlideStreamKeepWarm {
                session_id,
                timeout_ms: PHONE_DRAWER_KEEP_WARM_MS,
            });
        }
        self.phase = SlidePhase::Hidden;
        self.phone_pinned = false;
        self.drawer_opened_at = None;
        self.drawer_pointer_seen = false;
        self.drawer_leave_since = None;
        self.anim_t = 0.0;
        self.local_snapshot = None;
        self.hud_revealed = false;
        self.hud_reveal_t = 0.0;
        self.hud_hide_at = None;
        self.popover_open = false;
        self.ime_open = false;
        self.hotkeys_open = false;
        self.esc_last_pressed_at = None;
        self.return_edge_armed = false;
        self.return_edge_dwell_since = None;
        self.placed = false;
        cmds
    }

    /// Fully resets the slide viewport, releasing inputs and stopping any active USP stream.
    pub(crate) fn reset(&mut self) -> Vec<UiCommand> {
        let mut cmds = self.viewer.release_all_control_now();
        if let Some(stop_cmd) = self.viewer.stop_stream() {
            cmds.push(stop_cmd);
        }
        self.viewer.target = None;
        self.viewer.clear_frame_state();
        self.phase = SlidePhase::Hidden;
        self.presentation = SlidePresentation::FullDisplay;
        self.target = None;
        self.phone_pinned = false;
        self.drawer_opened_at = None;
        self.drawer_pointer_seen = false;
        self.drawer_leave_since = None;
        self.anim_t = 0.0;
        self.local_snapshot = None;
        self.hud_revealed = false;
        self.hud_reveal_t = 0.0;
        self.hud_hide_at = None;
        self.popover_open = false;
        self.ime_open = false;
        self.hotkeys_open = false;
        self.esc_last_pressed_at = None;
        self.return_edge_armed = false;
        self.return_edge_dwell_since = None;
        self.placed = false;
        cmds
    }

    // Forwarding helpers so `main.rs` can route USP push events identically to `RemoteViewerState`.

    pub(crate) fn matches_active_usp_frame(&self, frame: &UspUiFrame) -> bool {
        self.viewer.matches_active_usp_frame(frame)
    }

    pub(crate) fn on_usp_started(
        &mut self,
        request_id: u64,
        session_id: u64,
        target: &UiTarget,
        mode: unbezel_runtime::UspStreamMode,
    ) {
        self.viewer.on_usp_started(request_id, session_id, target, mode);
    }

    pub(crate) fn on_usp_frame(&mut self, frame: UspUiFrame) {
        self.viewer.on_usp_frame(frame);
    }

    pub(crate) fn on_usp_cursor(&mut self, cur: UspUiCursor) {
        self.viewer.on_usp_cursor(cur);
    }

    pub(crate) fn on_usp_telemetry(
        &mut self,
        request_id: u64,
        target: &UiTarget,
        telemetry: unbezel_runtime::StreamTelemetrySnapshot,
    ) {
        self.viewer.on_usp_telemetry(request_id, target, telemetry);
    }

    pub(crate) fn on_usp_stopped(
        &mut self,
        request_id: u64,
        session_id: Option<u64>,
        target: &UiTarget,
        reason: Option<String>,
        is_error: bool,
    ) {
        self.viewer
            .on_usp_stopped(request_id, session_id, target, reason, is_error);
    }

    /// Advances slide-in / slide-out and HUD reveal animations. Returns `true` if another frame
    /// should be scheduled immediately.
    pub(crate) fn advance_animation(&mut self, now: Instant) -> bool {
        let dt = now
            .saturating_duration_since(self.last_frame_at)
            .as_secs_f32()
            .clamp(0.0, 0.05);
        self.last_frame_at = now;
        let mut animating = false;

        let (slide_in_secs, slide_out_secs) = match self.presentation {
            SlidePresentation::FullDisplay => (SLIDE_IN_SECS, SLIDE_OUT_SECS),
            SlidePresentation::PhoneDrawer => (PHONE_DRAWER_SLIDE_IN_SECS, PHONE_DRAWER_SLIDE_OUT_SECS),
        };

        match self.phase {
            SlidePhase::Hidden => {
                self.anim_t = 0.0;
            }
            SlidePhase::SlidingIn => {
                self.anim_t = (self.anim_t + dt / slide_in_secs).min(1.0);
                if self.anim_t >= 0.998 {
                    self.anim_t = 1.0;
                    self.phase = SlidePhase::Active;
                } else {
                    animating = true;
                }
            }
            SlidePhase::Active => {
                self.anim_t = 1.0;
            }
            SlidePhase::SlidingOut => {
                self.anim_t = (self.anim_t - dt / slide_out_secs).max(0.0);
                if self.anim_t <= 0.002 {
                    self.anim_t = 0.0;
                    self.phase = SlidePhase::Hidden;
                    self.local_snapshot = None;
                } else {
                    animating = true;
                }
            }
        }

        let hud_target = if self.hud_revealed && self.phase == SlidePhase::Active {
            1.0
        } else {
            0.0
        };
        if (self.hud_reveal_t - hud_target).abs() <= 0.005 {
            self.hud_reveal_t = hud_target;
        } else {
            if hud_target > self.hud_reveal_t {
                self.hud_reveal_t = (self.hud_reveal_t + dt / HUD_REVEAL_SECS).min(1.0);
            } else {
                self.hud_reveal_t = (self.hud_reveal_t - dt / HUD_REVEAL_SECS).max(0.0);
            }
            animating = true;
        }

        animating
    }

    /// Evaluates auto-hiding top-center HUD visibility based on pointer position and active popups.
    /// Returns an optional repaint delay if a hide grace timer is pending.
    pub(crate) fn update_hud_reveal(
        &mut self,
        now: Instant,
        pointer: Option<(f32, f32)>,
        win_w: f32,
    ) -> Option<Duration> {
        if self.phase != SlidePhase::Active {
            self.hud_revealed = false;
            self.hud_hide_at = None;
            return None;
        }
        let pinned_by_overlay = self.popover_open || self.hotkeys_open || self.ime_open;
        let in_zone = pointer_in_hud_hotzone(pointer, win_w, self.hud_revealed);
        if in_zone || pinned_by_overlay {
            self.hud_revealed = true;
            self.hud_hide_at = None;
            return None;
        }
        if self.hud_revealed {
            let hide_at = *self.hud_hide_at.get_or_insert(now + HUD_AUTO_HIDE_GRACE);
            if now >= hide_at {
                self.hud_revealed = false;
                self.hud_hide_at = None;
            } else {
                return Some(hide_at.saturating_duration_since(now));
            }
        }
        None
    }

    /// Evaluates return-edge dwell at `self.edge.opposite()` while `SlidePhase::Active` and
    /// relative pointer lock is inactive.
    ///
    /// Anti-bounce: suppresses return until the pointer first moves `> 24 px` inward away from
    /// `edge.opposite()`. Once armed, dwelling within `<= 3 px` of `edge.opposite()` for
    /// `>= 110 ms` triggers `(true, None)` to slide smoothly back to local.
    pub(crate) fn update_return_edge_dwell(
        &mut self,
        now: Instant,
        pointer: Option<(f32, f32)>,
        win_w: f32,
        win_h: f32,
    ) -> (bool, Option<Duration>) {
        if self.phase != SlidePhase::Active
            || self.viewer.relative_pointer_lock
            || self.viewer.ime_open
            || self.popover_open
            || self.hotkeys_open
            || win_w < 64.0
            || win_h < 64.0
        {
            self.return_edge_dwell_since = None;
            return (false, None);
        }
        let Some((px, py)) = pointer else {
            self.return_edge_dwell_since = None;
            return (false, None);
        };
        let dist_from_return = match self.edge.opposite() {
            Edge::Left => px.max(0.0),
            Edge::Right => (win_w - 1.0 - px).max(0.0),
            Edge::Top => py.max(0.0),
            Edge::Bottom => (win_h - 1.0 - py).max(0.0),
        };
        if !self.return_edge_armed {
            if dist_from_return > RETURN_EDGE_ARM_INWARD_PX {
                self.return_edge_armed = true;
            }
            self.return_edge_dwell_since = None;
            return (false, None);
        }
        if dist_from_return <= RETURN_EDGE_BAND_PX {
            let since = *self.return_edge_dwell_since.get_or_insert(now);
            let elapsed = now.saturating_duration_since(since);
            if elapsed >= RETURN_EDGE_DWELL {
                self.return_edge_dwell_since = None;
                self.return_edge_armed = false;
                return (true, None);
            }
            return (false, Some(RETURN_EDGE_DWELL.saturating_sub(elapsed)));
        }
        self.return_edge_dwell_since = None;
        (false, None)
    }

    /// Pure auto-collapse timer for an unpinned `PhoneDrawer` when the pointer moves back out onto
    /// the local desktop.
    ///
    /// - Pinned drawers, active drags, open popovers/menus, and open IME input never auto-collapse.
    /// - Before the pointer first enters the drawer, waits `PHONE_DRAWER_ENTER_GRACE` (650 ms).
    /// - Once outside past enter grace, starts `PHONE_DRAWER_LEAVE_GRACE` (380 ms) and triggers
    ///   `(true, None)` to slide smoothly back closed.
    pub(crate) fn update_phone_drawer_auto_collapse(
        &mut self,
        now: Instant,
        pointer_inside: Option<bool>,
    ) -> (bool, Option<Duration>) {
        if self.presentation != SlidePresentation::PhoneDrawer
            || self.phase != SlidePhase::Active
            || self.phone_pinned
            || self.popover_open
            || self.hotkeys_open
            || self.ime_open
            || self.viewer.ime_open
            || self.viewer.drag_left_down
            || self.viewer.drag_middle_down
            || self.viewer.relative_pointer_lock
        {
            self.drawer_leave_since = None;
            return (false, None);
        }
        match pointer_inside {
            Some(true) => {
                self.drawer_pointer_seen = true;
                self.drawer_leave_since = None;
                (false, None)
            }
            None => (false, None),
            Some(false) => {
                if !self.drawer_pointer_seen {
                    let opened = self.drawer_opened_at.unwrap_or(now);
                    let elapsed = now.saturating_duration_since(opened);
                    if elapsed < PHONE_DRAWER_ENTER_GRACE {
                        self.drawer_leave_since = None;
                        return (false, Some(PHONE_DRAWER_ENTER_GRACE.saturating_sub(elapsed)));
                    }
                }
                let since = *self.drawer_leave_since.get_or_insert(now);
                let elapsed = now.saturating_duration_since(since);
                if elapsed >= PHONE_DRAWER_LEAVE_GRACE {
                    self.drawer_leave_since = None;
                    (true, None)
                } else {
                    (false, Some(PHONE_DRAWER_LEAVE_GRACE.saturating_sub(elapsed)))
                }
            }
        }
    }
}

/// Resolves signed logical OS monitor bounds for `monitor_index` from live `cpui` monitor bounds
/// (supporting negative secondary-monitor origins and Windows `HiDPI` logical coordinates), falling
/// back to `fallback` when headless.
pub(crate) fn resolve_logical_monitor_bounds(
    monitors: &[Rect],
    monitor_index: usize,
    fallback: Rect,
) -> Rect {
    if let Some(&b) = monitors.get(monitor_index).or_else(|| monitors.first())
        && b.w >= 320.0
        && b.h >= 240.0
    {
        return b;
    }
    fallback
}

/// Paints the subtle directional drop shadow and `#284EF5` cobalt seam sheen between panes during slide.
fn paint_slide_seam(p: &mut Painter<'_>, edge: Edge, alpha: f32) {
    if alpha <= 0.01 {
        return;
    }
    let (w, h) = p.size();
    let cobalt = Color::hex(0x284EF5);
    let shadow = Color::hex(0x020617);
    match edge {
        Edge::Right | Edge::Left => {
            let angle = if edge == Edge::Right { 90.0 } else { 270.0 };
            p.fill_gradient(
                Rect::new(0.0, 0.0, w, h),
                0.0,
                GradientShape::Linear(angle),
                &[
                    ColorStop::new(shadow.alpha(0.0), 0.0),
                    ColorStop::new(shadow.alpha(0.32 * alpha), 0.42),
                    ColorStop::new(cobalt.alpha(0.88 * alpha), 0.5),
                    ColorStop::new(cobalt.alpha(0.22 * alpha), 0.58),
                    ColorStop::new(cobalt.alpha(0.0), 1.0),
                ],
            );
            // Crisp 2px cobalt seam core
            let cx = (w * 0.5 - 1.0).max(0.0);
            p.rect(Rect::new(cx, 0.0, 2.0, h), cobalt.alpha(0.95 * alpha));
        }
        Edge::Top | Edge::Bottom => {
            let angle = if edge == Edge::Bottom { 180.0 } else { 0.0 };
            p.fill_gradient(
                Rect::new(0.0, 0.0, w, h),
                0.0,
                GradientShape::Linear(angle),
                &[
                    ColorStop::new(shadow.alpha(0.0), 0.0),
                    ColorStop::new(shadow.alpha(0.32 * alpha), 0.42),
                    ColorStop::new(cobalt.alpha(0.88 * alpha), 0.5),
                    ColorStop::new(cobalt.alpha(0.22 * alpha), 0.58),
                    ColorStop::new(cobalt.alpha(0.0), 1.0),
                ],
            );
            let cy = (h * 0.5 - 1.0).max(0.0);
            p.rect(Rect::new(0.0, cy, w, 2.0), cobalt.alpha(0.95 * alpha));
        }
    }
}

/// Renders the auto-hiding top-center floating capsule HUD (matching `control_banner.rs` visual language).
#[allow(clippy::too_many_lines)]
fn render_slide_hud_capsule(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    state: &mut SlideViewportState,
    win_w: f32,
    commands: &mut Vec<UiCommand>,
    actions: &mut SlideViewportActions,
) -> Option<Rect> {
    let theme = ui.theme();
    let reveal_t = ease_out_cubic(state.hud_reveal_t);
    if reveal_t <= 0.01 && !state.hud_revealed {
        // Quiet 44×4 whisper handle at top-center so users always know where to reveal the HUD.
        if state.phase == SlidePhase::Active {
            let handle_w = 48.0;
            let left = (win_w - handle_w) * 0.5;
            ui.row()
                .absolute()
                .top(6)
                .left(left)
                .w(handle_w)
                .h(4)
                .rounded(2)
                .bg(Color::hex(0xE2E8F0).alpha(0.34))
                .children(|_| {});
        }
        return None;
    }

    let compact = win_w < 900.0;
    let device_name = state
        .target
        .as_ref()
        .map_or_else(|| "远程设备".to_owned(), |t| {
            if let UiTarget::Peer(id) = t
                && let Some(peer) = snap
                    .connected_peers
                    .iter()
                    .find(|p| p.device.id.as_str() == id)
                && !peer.device.name.trim().is_empty()
            {
                return peer.device.name.clone();
            }
            t.display_label(snap.local_id()).to_owned()
        });
    let dot_color = if state.viewer.last_error.is_some() {
        Color::hex(0xEF4444)
    } else if state.viewer.stream_status == UspStreamStatus::Starting {
        Color::hex(0xF59E0B)
    } else if state.viewer.is_live_control_active() {
        Color::hex(0x10B981)
    } else {
        theme.accent
    };
    let monitors = target_monitors_for(snap, state.target.as_ref());
    let display_options = build_display_options(monitors);

    let max_capsule_w = (win_w - 24.0).max(320.0);
    let y_offset = -HUD_CAPSULE_H * (1.0 - reveal_t) + HUD_CAPSULE_TOP * reveal_t;
    let pill_theme = Theme {
        radius: 10.0,
        ..theme
    };

    let mut return_clicked = false;
    let mut handoff_clicked = false;
    let mut capsule_rect = None;

    ui.row()
        .absolute()
        .top(y_offset)
        .left(0)
        .w(win_w)
        .justify_center()
        .children(|ui| {
            let ((), resp) = ui
                .row()
                .h(HUD_CAPSULE_H)
                .max_w(max_capsule_w)
                .px(if compact { 10 } else { 12 })
                .gap(if compact { 5 } else { 8 })
                .rounded(14)
                .bg(theme.surface.alpha(0.97 * reveal_t.max(0.25)))
                .border(1, theme.border_strong.alpha(reveal_t.max(0.25)))
                .shadow(18, 4, a_card_shadow())
                .items_center()
                .children_with_response(|ui| {
                    ui.with_theme(pill_theme, |ui| {
                        // Online/mode dot + device name
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.row()
                                .w(8)
                                .h(8)
                                .rounded(4)
                                .bg(dot_color)
                                .children(|_| {});
                            ui.row()
                                .max_w(if compact { 92 } else { 148 })
                                .children(|ui| {
                                    ui.text(&device_name)
                                        .text_sm()
                                        .font_semibold()
                                        .truncate()
                                        .tooltip(&device_name);
                                });
                        });

                        // Multi-monitor picker (only if >= 2 monitors)
                        if display_options.len() >= 2
                            && ui
                                .select(&mut state.viewer.display_index, &display_options)
                                .small()
                                .w(if compact { 84 } else { 112 })
                                .changed()
                            && state.viewer.is_usp_active()
                            && let Some(cmd) = state.viewer.start_stream()
                        {
                            commands.push(cmd);
                        }

                        // 控制 / 仅看 segmented toggle
                        render_control_mode_segmented(ui, &mut state.viewer, commands);

                        // Audio mute toggle
                        render_audio_toggle_button(ui, &mut state.viewer, commands);

                        // Compact telemetry pill -> quality/mode/resolution/FEC popover
                        state.popover_open =
                            render_telemetry_quality_popover(ui, &mut state.viewer, commands);

                        // On-demand IME input toggle
                        render_ime_toggle_button(ui, &mut state.viewer);
                        state.ime_open = state.viewer.ime_open;

                        // Platform hotkeys dropdown (including relative lock & Ctrl+Alt+Del)
                        state.hotkeys_open = render_hotkeys_menu_button(
                            ui,
                            snap,
                            &mut state.viewer,
                            compact,
                            commands,
                        );

                        // Subtle divider separating viewport actions
                        ui.row()
                            .w(1)
                            .h(20)
                            .bg(theme.border)
                            .children(|_| {});

                        // 切为窗口 (seamless stream handoff to standalone remote_viewer)
                        if ui
                            .button("切为窗口")
                            .icon(IconName::FloatingWindow)
                            .outline()
                            .small()
                            .tooltip("将当前实时串流无缝切换为独立窗口（不断流）")
                            .clicked()
                        {
                            handoff_clicked = true;
                        }

                        // 返回本机 (Esc × 2)
                        if ui
                            .button("返回本机")
                            .primary()
                            .small()
                            .tooltip("滑回本机桌面（也可双击 Esc）")
                            .clicked()
                        {
                            return_clicked = true;
                        }
                    });
                });
            capsule_rect = Some(resp.rect());
        });

    if handoff_clicked {
        actions.handoff_to_window = true;
    } else if return_clicked {
        let now = Instant::now();
        commands.extend(state.begin_slide_out(now));
        commands.push(UiCommand::EmergencyEscape);
        actions.return_to_local = true;
    }

    capsule_rect
}

#[cfg(not(test))]
fn phone_drawer_global_pointer(ui: &Ui<'_>) -> Option<(f32, f32)> {
    #[cfg(windows)]
    {
        let (index, x, y) = unbezel_platform::win::pointer_on_monitor()?;
        let monitor = ui.monitors().get(index)?;
        Some((
            monitor.bounds.x + x / monitor.scale,
            monitor.bounds.y + y / monitor.scale,
        ))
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

fn phone_drawer_pointer_inside(
    ui: &Ui<'_>,
    state: &SlideViewportState,
    win_w: f32,
    win_h: f32,
) -> Option<bool> {
    if let Some((px, py)) = ui.pointer() {
        return Some((0.0..=win_w).contains(&px) && (0.0..=win_h).contains(&py));
    }
    #[cfg(not(test))]
    {
        let rect = ui
            .window_position()
            .map_or(state.drawer_window_bounds, |(x, y)| {
                Rect::new(x, y, win_w, win_h)
            });
        let halo = PHONE_DRAWER_POINTER_HALO;
        phone_drawer_global_pointer(ui).map(|(gx, gy)| {
            gx >= rect.x - halo
                && gx <= rect.x + rect.w + halo
                && gy >= rect.y - halo
                && gy <= rect.y + rect.h + halo
        })
    }
    #[cfg(test)]
    {
        let _ = (win_w, win_h);
        if state.drawer_pointer_seen {
            Some(false)
        } else {
            None
        }
    }
}

fn slide_device_display_name(snap: &AppSnapshot, target: Option<&UiTarget>) -> String {
    target.map_or_else(
        || "远程设备".to_owned(),
        |t| {
            if let UiTarget::Peer(id) = t
                && let Some(peer) = snap
                    .connected_peers
                    .iter()
                    .find(|p| p.device.id.as_str() == id)
                && !peer.device.name.trim().is_empty()
            {
                return peer.device.name.clone();
            }
            t.display_label(snap.local_id()).to_owned()
        },
    )
}

/// Renders the compact edge-docked Phone Drawer presentation (`SlidePresentation::PhoneDrawer`).
#[allow(clippy::too_many_lines)]
fn render_phone_drawer_viewport(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    state: &mut SlideViewportState,
    now: Instant,
    commands: &mut Vec<UiCommand>,
    actions: &mut SlideViewportActions,
) {
    let os_monitors: Vec<Rect> = ui.monitors().iter().map(|m| m.bounds).collect();
    let resolved_monitor =
        resolve_logical_monitor_bounds(&os_monitors, state.monitor_index, state.monitor_bounds);
    let live_aspect = phone_target_aspect(snap, state.target.as_ref(), state.viewer.last_frame.as_ref());
    let aspect_changed = (live_aspect - state.drawer_aspect).abs() > 0.08;
    let monitor_changed = !os_monitors.is_empty() && resolved_monitor != state.monitor_bounds;
    if !state.placed || monitor_changed || aspect_changed {
        state.monitor_bounds = resolved_monitor;
        if aspect_changed {
            state.drawer_aspect = live_aspect;
        }
        let drawer_bounds = compute_phone_drawer_window_bounds(
            state.edge,
            resolved_monitor,
            state.drawer_aspect,
            state.drawer_anchor_frac,
        );
        state.drawer_window_bounds = drawer_bounds;
        if drawer_bounds.w >= 260.0 && drawer_bounds.h >= 320.0 {
            ui.set_window_size(drawer_bounds.w, drawer_bounds.h);
            ui.set_window_position(drawer_bounds.x, drawer_bounds.y);
        }
        state.placed = true;
    }

    // Local double-Esc quick collapse when IME pill isn't consuming Esc.
    if state.phase == SlidePhase::Active && !state.viewer.ime_open && ui.key_pressed(Key::Escape) {
        let is_double = state
            .esc_last_pressed_at
            .is_some_and(|prev| now.saturating_duration_since(prev) <= DOUBLE_ESC_WINDOW);
        if is_double {
            commands.extend(state.begin_slide_out(now));
            commands.push(UiCommand::EmergencyEscape);
            actions.return_to_local = true;
        } else {
            state.esc_last_pressed_at = Some(now);
        }
    }

    let (win_w, win_h) = ui.window_size();
    let file_hover_remote = handle_remote_file_drop(ui, snap, &mut state.viewer, now, commands);
    let pointer_inside = if file_hover_remote {
        Some(true)
    } else {
        phone_drawer_pointer_inside(ui, state, win_w, win_h)
    };
    let (collapse_now, collapse_delay) =
        state.update_phone_drawer_auto_collapse(now, pointer_inside);
    if collapse_now {
        commands.extend(state.begin_slide_out(now));
        actions.return_to_local = true;
    } else if let Some(delay) = collapse_delay {
        ui.request_repaint_after(delay);
    } else {
        #[cfg(not(test))]
        if state.phase == SlidePhase::Active && !state.phone_pinned {
            ui.request_repaint_after(Duration::from_millis(120));
        }
    }

    if state.advance_animation(now) {
        ui.request_repaint();
    }
    if state.phase == SlidePhase::Hidden {
        actions.close_viewport = true;
        return;
    }

    let (dx, dy) = compute_phone_drawer_slide_offset(state.edge, win_w, win_h, state.anim_t);
    let is_animating = state.anim_t < 0.998;
    let pointer_blocked_by_slide =
        state.phase == SlidePhase::SlidingOut || state.anim_t < 0.45;
    let theme = ui.theme();
    let pill_theme = Theme {
        radius: 10.0,
        ..theme
    };
    let device_name = slide_device_display_name(snap, state.target.as_ref());
    let dot_color = if state.viewer.last_error.is_some() {
        Color::hex(0xEF4444)
    } else if state.viewer.stream_status == UspStreamStatus::Starting {
        Color::hex(0xF59E0B)
    } else if state.viewer.is_live_control_active() {
        Color::hex(0x10B981)
    } else {
        theme.accent
    };

    let pad = PHONE_DRAWER_SHADOW_PAD;
    let card_w = (win_w - pad * 2.0).max(240.0);
    let card_h = (win_h - pad * 2.0).max(300.0);
    let stage_w = card_w;
    let stage_h = (card_h - PHONE_DRAWER_HEADER_H - PHONE_NAV_BAR_HEIGHT - 2.0).max(140.0);
    let mut collapse_clicked = false;
    let mut handoff_clicked = false;
    let mut overlay_rects: Vec<Rect> = Vec::new();
    let pointer_blocked = pointer_blocked_by_slide
        || state.popover_open
        || state.hotkeys_open
        || (state.viewer.ime_open
            && ui
                .pointer()
                .is_some_and(|(_, py)| py >= win_h - pad - PHONE_NAV_BAR_HEIGHT - 88.0));

    ui.container(Style::stack().w(win_w).h(win_h).overflow_hidden())
        .children(|ui| {
            ui.container(
                Style::stack()
                    .absolute()
                    .left(dx)
                    .top(dy)
                    .w(win_w)
                    .h(win_h),
            )
            .children(|ui| {
                // Subtle cobalt seam handle flush against the docked screen edge
                let seam_accent = Color::hex(0x284EF5).alpha(0.72);
                match state.edge {
                    Edge::Right => {
                        let bar_h = 54.0_f32.min(card_h * 0.4);
                        ui.row()
                            .absolute()
                            .left((win_w - 3.0).max(0.0))
                            .top((win_h - bar_h) * 0.5)
                            .w(3)
                            .h(bar_h)
                            .rounded(2)
                            .bg(seam_accent)
                            .children(|_| {});
                    }
                    Edge::Left => {
                        let bar_h = 54.0_f32.min(card_h * 0.4);
                        ui.row()
                            .absolute()
                            .left(0)
                            .top((win_h - bar_h) * 0.5)
                            .w(3)
                            .h(bar_h)
                            .rounded(2)
                            .bg(seam_accent)
                            .children(|_| {});
                    }
                    Edge::Top => {
                        let bar_w = 54.0_f32.min(card_w * 0.4);
                        ui.row()
                            .absolute()
                            .left((win_w - bar_w) * 0.5)
                            .top(0)
                            .w(bar_w)
                            .h(3)
                            .rounded(2)
                            .bg(seam_accent)
                            .children(|_| {});
                    }
                    Edge::Bottom => {
                        let bar_w = 54.0_f32.min(card_w * 0.4);
                        ui.row()
                            .absolute()
                            .left((win_w - bar_w) * 0.5)
                            .top((win_h - 3.0).max(0.0))
                            .w(bar_w)
                            .h(3)
                            .rounded(2)
                            .bg(seam_accent)
                            .children(|_| {});
                    }
                }

                // Floating rounded Phone Drawer sheet
                ui.container(
                    Style::column()
                        .absolute()
                        .left(pad)
                        .top(pad)
                        .w(card_w)
                        .h(card_h)
                        .rounded(18)
                        .bg(theme.surface)
                        .border(1, theme.border_strong)
                        .shadow(18, 6, a_card_shadow())
                        .overflow_hidden(),
                )
                .children(|ui| {
                    // Compact 42px light header bar
                    ui.row()
                        .w_fill()
                        .h(PHONE_DRAWER_HEADER_H)
                        .px(8)
                        .gap(4)
                        .bg(theme.surface)
                        .items_center()
                        .children(|ui| {
                            ui.with_theme(pill_theme, |ui| {
                                ui.row()
                                    .w(8)
                                    .h(8)
                                    .rounded(4)
                                    .bg(dot_color)
                                    .children(|_| {});
                                ui.row().max_w(86).children(|ui| {
                                    ui.text(&device_name)
                                        .text_sm()
                                        .font_semibold()
                                        .truncate()
                                        .tooltip(&device_name);
                                });

                                ui.spacer();

                                state.popover_open = render_telemetry_quality_popover(
                                    ui,
                                    &mut state.viewer,
                                    commands,
                                );
                                render_audio_toggle_button(ui, &mut state.viewer, commands);

                                let (pin_label, pin_tip) = if state.phone_pinned {
                                    ("取消固定", "取消固定（移出鼠标自动收起）")
                                } else {
                                    ("固定", "固定在屏边（移出鼠标不自动收起）")
                                };
                                let pin_btn = ui
                                    .button(pin_label)
                                    .icon(IconName::Pin)
                                    .icon_only()
                                    .small()
                                    .tooltip(pin_tip);
                                let pin_btn = if state.phone_pinned {
                                    pin_btn.primary()
                                } else {
                                    pin_btn.ghost()
                                };
                                if pin_btn.clicked() {
                                    state.phone_pinned = !state.phone_pinned;
                                    state.drawer_leave_since = None;
                                }

                                if ui
                                    .button("切为窗口")
                                    .icon(IconName::FloatingWindow)
                                    .icon_only()
                                    .ghost()
                                    .small()
                                    .tooltip("切为可自由拖动的独立手机小窗（不断流）")
                                    .clicked()
                                {
                                    handoff_clicked = true;
                                }

                                if ui
                                    .button("收起")
                                    .icon(IconName::Close)
                                    .icon_only()
                                    .ghost()
                                    .small()
                                    .tooltip("收起手机小窗（也可双击 Esc）")
                                    .clicked()
                                {
                                    collapse_clicked = true;
                                }
                            });
                        });

                    ui.separator();

                    // Live phone screen stage + top drop/error banner + on-demand floating IME pill
                    ui.stack()
                        .w_fill()
                        .h(Sizing::FILL)
                        .bg(Color::hex(STAGE_BACKDROP_HEX))
                        .children(|ui| {
                            render_remote_frame_stage(
                                ui,
                                snap,
                                &mut state.viewer,
                                stage_w,
                                stage_h,
                                2.0,
                                false,
                                pointer_blocked,
                                commands,
                            );

                            if !is_animating {
                                render_stage_top_banners(
                                    ui,
                                    snap,
                                    &mut state.viewer,
                                    file_hover_remote,
                                    &mut overlay_rects,
                                    commands,
                                );

                                if let Some(ime_rect) =
                                    render_floating_ime_pill(ui, &mut state.viewer, commands)
                                {
                                    overlay_rects.push(ime_rect);
                                }
                            }
                        });

                    ui.separator();

                    // Shared compact Android/Phone bottom navigation bar
                    render_phone_nav_bar(ui, &mut state.viewer, commands);
                    state.ime_open = state.viewer.ime_open;
                });
            });
        });

    if handoff_clicked {
        actions.handoff_to_window = true;
    } else if collapse_clicked {
        commands.extend(state.begin_slide_out(now));
        commands.push(UiCommand::EmergencyEscape);
        actions.return_to_local = true;
    }

    if state.phase == SlidePhase::Active {
        sync_remote_window_keyboard_passthrough(ui, &mut state.viewer, commands);
    }
}

/// Renders the borderless Slide-In Viewport window (`FullDisplay` or `PhoneDrawer`).
#[allow(clippy::too_many_lines)]
pub(crate) fn render_slide_viewport_window(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    state: &mut SlideViewportState,
    commands: &mut Vec<UiCommand>,
) -> SlideViewportActions {
    let mut actions = SlideViewportActions::default();
    let now = Instant::now();

    if state.phase == SlidePhase::Hidden {
        actions.close_viewport = true;
        return actions;
    }

    // Sync target validity (auto slide-out if peer disconnects while active).
    if let Some(stop_cmd) = state.viewer.sync_target_from_snapshot(snap) {
        commands.push(stop_cmd);
    }
    commands.extend(state.viewer.take_pending_control_release());
    if state.viewer.target.is_none() && state.phase != SlidePhase::SlidingOut {
        commands.extend(state.begin_slide_out(now));
        actions.return_to_local = true;
    }
    state.target = state.viewer.target.clone();

    if let Some(cmd) = state.viewer.poll_scheduled_capture(ui) {
        commands.push(cmd);
    }
    if state.viewer.auto_stream_pending
        && state.phase == SlidePhase::Active
        && state.viewer.is_remote_target()
        && !state.viewer.is_usp_active()
        && state.viewer.last_error.is_none()
        && let Some(cmd) = state.viewer.start_stream()
    {
        commands.push(cmd);
    }

    if state.presentation == SlidePresentation::PhoneDrawer {
        render_phone_drawer_viewport(ui, snap, state, now, commands, &mut actions);
        return actions;
    }

    // Place window cleanly onto the true signed logical OS monitor bounds on first frame or
    // monitor topology change (matching control_banner.rs / table_drawer.rs).
    let os_monitors: Vec<Rect> = ui.monitors().iter().map(|m| m.bounds).collect();
    let resolved_bounds =
        resolve_logical_monitor_bounds(&os_monitors, state.monitor_index, state.monitor_bounds);
    if !state.placed || (!os_monitors.is_empty() && resolved_bounds != state.monitor_bounds) {
        state.monitor_bounds = resolved_bounds;
        if resolved_bounds.w >= 320.0 && resolved_bounds.h >= 240.0 {
            ui.set_window_size(resolved_bounds.w, resolved_bounds.h);
            ui.set_window_position(resolved_bounds.x, resolved_bounds.y);
        }
        state.placed = true;
    }

    // Local double-Esc quick return when IME pill isn't consuming Esc.
    if state.phase == SlidePhase::Active && !state.viewer.ime_open && ui.key_pressed(Key::Escape) {
        let is_double = state
            .esc_last_pressed_at
            .is_some_and(|prev| now.saturating_duration_since(prev) <= DOUBLE_ESC_WINDOW);
        if is_double {
            commands.extend(state.begin_slide_out(now));
            commands.push(UiCommand::EmergencyEscape);
            actions.return_to_local = true;
        } else {
            state.esc_last_pressed_at = Some(now);
        }
    }

    let (win_w, win_h) = ui.window_size();
    let pointer = ui.pointer();
    let (return_edge_triggered, return_dwell_delay) =
        state.update_return_edge_dwell(now, pointer, win_w, win_h);
    if return_edge_triggered {
        commands.extend(state.begin_slide_out(now));
        actions.return_to_local = true;
    } else if let Some(delay) = return_dwell_delay {
        ui.request_repaint_after(delay);
    }
    if let Some(delay) = state.update_hud_reveal(now, pointer, win_w) {
        ui.request_repaint_after(delay);
    }
    if state.advance_animation(now) {
        ui.request_repaint();
    }
    if state.phase == SlidePhase::Hidden {
        actions.close_viewport = true;
        return actions;
    }

    let file_hover_remote = handle_remote_file_drop(ui, snap, &mut state.viewer, now, commands);
    let layout = compute_slide_pane_layout(state.edge, win_w, win_h, state.anim_t);
    let is_animating = layout.eased < 0.999;

    let overlays_blocking = state.popover_open
        || state.hotkeys_open
        || (state.hud_revealed && pointer_in_hud_hotzone(pointer, win_w, true))
        || (state.viewer.ime_open && pointer.is_some_and(|(_, py)| py >= win_h - 86.0));
    let pointer_blocked = is_animating || overlays_blocking;

    ui.container(Style::stack().w(win_w).h(win_h).overflow_hidden())
        .children(|ui| {
            // Pane 1 (optional): synchronized local monitor snapshot sliding out to the opposite edge
            if is_animating
                && let Some(ref snapshot) = state.local_snapshot
            {
                let lr = layout.local_rect;
                ui.container(
                    Style::column()
                        .absolute()
                        .left(lr.x)
                        .top(lr.y)
                        .w(lr.w)
                        .h(lr.h)
                        .overflow_hidden(),
                )
                .children(|ui| {
                    ui.image(snapshot).size(lr.w, lr.h);
                });
            }

            // Pane 2: Remote full-display viewport sliding cleanly into place
            let rr = layout.remote_rect;
            let mut overlay_rects: Vec<Rect> = Vec::new();
            ui.container(
                Style::stack()
                    .absolute()
                    .left(rr.x)
                    .top(rr.y)
                    .w(rr.w)
                    .h(rr.h)
                    .overflow_hidden(),
            )
            .children(|ui| {
                render_remote_frame_stage(
                    ui,
                    snap,
                    &mut state.viewer,
                    rr.w,
                    rr.h,
                    0.0,
                    true,
                    pointer_blocked,
                    commands,
                );

                if !is_animating {
                    render_stage_top_banners(
                        ui,
                        snap,
                        &mut state.viewer,
                        file_hover_remote,
                        &mut overlay_rects,
                        commands,
                    );

                    if let Some(hud_rect) = render_slide_hud_capsule(
                        ui,
                        snap,
                        state,
                        rr.w,
                        commands,
                        &mut actions,
                    ) {
                        overlay_rects.push(hud_rect);
                    }

                    if let Some(ime_rect) =
                        render_floating_ime_pill(ui, &mut state.viewer, commands)
                    {
                        overlay_rects.push(ime_rect);
                    }
                    state.ime_open = state.viewer.ime_open;
                }
            });

            // Soft edge drop shadow & cobalt seam sheen between local & remote panes during slide
            if is_animating && layout.seam_alpha > 0.01 {
                let sr = layout.seam_rect;
                let edge = state.edge;
                let seam_alpha = layout.seam_alpha;
                ui.container(
                    Style::column()
                        .absolute()
                        .left(sr.x)
                        .top(sr.y)
                        .w(sr.w)
                        .h(sr.h),
                )
                .children(|ui| {
                    ui.canvas(sr.w, sr.h).paint(move |p| {
                        paint_slide_seam(p, edge, seam_alpha);
                    });
                });
            }
        });

    if state.phase == SlidePhase::Active {
        sync_remote_window_keyboard_passthrough(ui, &mut state.viewer, commands);
    }

    actions
}

/// State for the subtle 4 px cobalt edge-preheat glow bar while pushing against a `SlideScreen` edge.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EdgeGlowState {
    pub(crate) edge: Edge,
    pub(crate) progress: f32,
    pub(crate) monitor_bounds: Rect,
    pub(crate) monitor_index: usize,
    pub(crate) placed: bool,
}

impl Default for EdgeGlowState {
    fn default() -> Self {
        Self {
            edge: Edge::Right,
            progress: 0.0,
            monitor_bounds: Rect::new(0.0, 0.0, 1440.0, 900.0),
            monitor_index: 0,
            placed: false,
        }
    }
}

/// Renders the click-through 4 px cobalt edge-preheat glow bar (`progress: 0.0..=1.0`).
pub(crate) fn render_edge_glow_window(
    ui: &mut Ui<'_>,
    state: &mut EdgeGlowState,
    close_glow: &mut bool,
) {
    let progress = state.progress.clamp(0.0, 1.0);
    if progress <= 0.005 {
        state.placed = false;
        *close_glow = true;
        return;
    }
    let os_monitors: Vec<Rect> = ui.monitors().iter().map(|m| m.bounds).collect();
    let resolved_bounds =
        resolve_logical_monitor_bounds(&os_monitors, state.monitor_index, state.monitor_bounds);
    if !state.placed || (!os_monitors.is_empty() && resolved_bounds != state.monitor_bounds) {
        state.monitor_bounds = resolved_bounds;
        let r = compute_edge_glow_window_bounds(state.edge, resolved_bounds);
        ui.set_window_size(r.w, r.h);
        ui.set_window_position(r.x, r.y);
        state.placed = true;
    }
    let eased = ease_out_cubic(progress);
    let edge = state.edge;
    let (win_w, win_h) = ui.window_size();

    ui.canvas(win_w, win_h).paint(move |p| {
        let (w, h) = p.size();
        if w <= 0.5 || h <= 0.5 {
            return;
        }
        let cobalt = Color::hex(0x284EF5);
        let sky = Color::hex(0x60A5FA);
        let alpha = (0.28 + 0.72 * eased).clamp(0.0, 1.0);
        let span_ratio = 0.24 + 0.64 * eased;

        match edge {
            Edge::Left | Edge::Right => {
                let is_left = edge == Edge::Left;
                let bar_h = (h * span_ratio).max(48.0_f32.min(h)).min(h);
                let top = (h - bar_h) * 0.5;
                let aura_rect = Rect::new(0.0, top, w, bar_h);
                let angle = if is_left { 90.0 } else { 270.0 };
                p.fill_gradient(
                    aura_rect,
                    2.0,
                    GradientShape::Linear(angle),
                    &[
                        ColorStop::new(cobalt.alpha(0.55 * alpha), 0.0),
                        ColorStop::new(sky.alpha(0.24 * alpha), 0.45),
                        ColorStop::new(cobalt.alpha(0.0), 1.0),
                    ],
                );
                let core_x = if is_left {
                    0.0
                } else {
                    (w - EDGE_GLOW_CORE_PX).max(0.0)
                };
                p.rounded(
                    Rect::new(core_x, top, EDGE_GLOW_CORE_PX, bar_h),
                    2.0,
                    cobalt.alpha(alpha),
                );
            }
            Edge::Top | Edge::Bottom => {
                let is_top = edge == Edge::Top;
                let bar_w = (w * span_ratio).max(48.0_f32.min(w)).min(w);
                let left = (w - bar_w) * 0.5;
                let aura_rect = Rect::new(left, 0.0, bar_w, h);
                let angle = if is_top { 180.0 } else { 0.0 };
                p.fill_gradient(
                    aura_rect,
                    2.0,
                    GradientShape::Linear(angle),
                    &[
                        ColorStop::new(cobalt.alpha(0.55 * alpha), 0.0),
                        ColorStop::new(sky.alpha(0.24 * alpha), 0.45),
                        ColorStop::new(cobalt.alpha(0.0), 1.0),
                    ],
                );
                let core_y = if is_top {
                    0.0
                } else {
                    (h - EDGE_GLOW_CORE_PX).max(0.0)
                };
                p.rounded(
                    Rect::new(left, core_y, bar_w, EDGE_GLOW_CORE_PX),
                    2.0,
                    cobalt.alpha(alpha),
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_proto::{
        DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, MonitorRect, Platform,
    };
    use unbezel_runtime::{HubPeerSnapshot, StreamTelemetrySnapshot, UspStreamMode};

    fn make_peer_snap(id: &str, name: &str, platform: Platform, monitors: Vec<MonitorRect>) -> AppSnapshot {
        let mut snap = AppSnapshot::default();
        let dev = DeviceInfo::new(
            DeviceId::new(id),
            name.to_owned(),
            platform,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        snap.connected_peers.push(HubPeerSnapshot {
            device: dev,
            fingerprint: "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff".into(),
            origin_x_mm: 500.0,
            origin_y_mm: 0.0,
            rtt_ms: 1.0,
            remote_addr: String::new(),
            connected: true,
            generation: 0,
            layout_conflict: false,
            screen_off: false,
            monitors,
            connection_path: unbezel_transport::ConnectionPath::default(),
        });
        snap
    }

    fn make_frame(target: UiTarget, req_id: u64, session_id: u64, w: u32, h: u32) -> UspUiFrame {
        UspUiFrame {
            request_id: req_id,
            session_id,
            target,
            width: w,
            height: h,
            logical_width: w,
            logical_height: h,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::from(vec![0x44; (w * h * 4) as usize]),
            telemetry: StreamTelemetrySnapshot {
                session_id,
                fps: 60.0,
                bitrate_kbps: 3_600,
                rtt_us: 1_100,
                loss_pct: 0.0,
                fec_recovered: 2,
                idle_ratio: 0.2,
                mode_label: "混合自适应".to_owned(),
                frame_prep_us: 110,
                quic_fallback: false,
                audio_active: true,
                audio_frames_rx: 90,
                audio_plc_frames: 0,
                relay_active: false,
                gpu_zero_copy: true,
                gpu_cas_active: true,
                ..StreamTelemetrySnapshot::default()
            },
        }
    }

    struct SlideTestApp {
        snap: AppSnapshot,
        state: SlideViewportState,
        commands: Vec<UiCommand>,
        last_actions: SlideViewportActions,
        saw_handoff: bool,
        saw_return: bool,
    }

    impl cpui::App for SlideTestApp {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let actions =
                render_slide_viewport_window(ui, &self.snap, &mut self.state, &mut self.commands);
            self.saw_handoff |= actions.handoff_to_window;
            self.saw_return |= actions.return_to_local;
            self.last_actions = actions;
        }
    }

    fn click_label(
        ctx: &mut cpui::Context,
        surface: &mut cpui::Offscreen,
        app: &mut impl cpui::App,
        label: &str,
    ) {
        let rect = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some(label))
            .and_then(|(_, n)| n.bounds())
            .unwrap_or_else(|| panic!("missing slide HUD control {label:?}"));
        let cx = rect.x0.midpoint(rect.x1) as f32;
        let cy = rect.y0.midpoint(rect.y1) as f32;
        for down in [false, true, false, false] {
            ctx.input.pointer = Some((cx, cy));
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(surface, app);
        }
    }

    #[test]
    fn slide_pane_layout_bounds_for_all_four_edges_and_animation_timing() {
        let (w, h) = (1440.0, 900.0);

        // At anim_t = 0.0: local occupies full screen; remote waits flush outside the configured edge.
        let r0 = compute_slide_pane_layout(Edge::Right, w, h, 0.0);
        assert_eq!(r0.local_rect, Rect::new(0.0, 0.0, w, h));
        assert_eq!(r0.remote_rect, Rect::new(w, 0.0, w, h));

        let l0 = compute_slide_pane_layout(Edge::Left, w, h, 0.0);
        assert_eq!(l0.remote_rect, Rect::new(-w, 0.0, w, h));

        let t0 = compute_slide_pane_layout(Edge::Top, w, h, 0.0);
        assert_eq!(t0.remote_rect, Rect::new(0.0, -h, w, h));

        let b0 = compute_slide_pane_layout(Edge::Bottom, w, h, 0.0);
        assert_eq!(b0.remote_rect, Rect::new(0.0, h, w, h));

        // Mid-slide (anim_t = 0.5): eased > 0.5 (ease_out_cubic), panes stay seamlessly flush!
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            let mid = compute_slide_pane_layout(edge, w, h, 0.5);
            assert!(mid.eased > 0.8 && mid.eased < 0.95, "ease_out_cubic(0.5)={}", mid.eased);
            assert!(mid.seam_alpha > 0.2);
            match edge {
                Edge::Right => {
                    assert!(((mid.local_rect.x + w) - mid.remote_rect.x).abs() < 0.01);
                }
                Edge::Left => {
                    assert!(((mid.remote_rect.x + w) - mid.local_rect.x).abs() < 0.01);
                }
                Edge::Top => {
                    assert!(((mid.remote_rect.y + h) - mid.local_rect.y).abs() < 0.01);
                }
                Edge::Bottom => {
                    assert!(((mid.local_rect.y + h) - mid.remote_rect.y).abs() < 0.01);
                }
            }
            // At anim_t = 1.0: remote covers the full monitor cleanly.
            let done = compute_slide_pane_layout(edge, w, h, 1.0);
            assert_eq!(done.remote_rect, Rect::new(0.0, 0.0, w, h));
            assert!(done.seam_alpha < 0.001);
        }

        // Verify 220ms slide-in & 190ms slide-out state machine progression.
        let mut st = SlideViewportState::default();
        let t_start = Instant::now();
        st.begin_slide_in(
            UiTarget::Peer("win".into()),
            Edge::Right,
            Rect::new(0.0, 0.0, w, h),
            0,
            t_start,
        );
        assert_eq!(st.phase, SlidePhase::SlidingIn);
        // Step in 40ms chunks (within 50ms clamp) up to 240ms -> completes into Active.
        for step in 1..=6 {
            st.advance_animation(t_start + Duration::from_millis(step * 40));
        }
        assert_eq!(st.phase, SlidePhase::Active);
        assert_eq!(st.anim_t, 1.0);

        let t_out = t_start + Duration::from_millis(300);
        st.begin_slide_out(t_out);
        assert_eq!(st.phase, SlidePhase::SlidingOut);
        for step in 1..=6 {
            st.advance_animation(t_out + Duration::from_millis(step * 40));
        }
        assert_eq!(st.phase, SlidePhase::Hidden);
        assert_eq!(st.anim_t, 0.0);
    }

    #[test]
    fn dual_pane_snapshot_translation_and_portrait_mobile_framing_render_cleanly() {
        let snap = make_peer_snap("iphone", "小熊 iPhone", Platform::Ios, Vec::new());
        let peer = UiTarget::Peer("iphone".into());
        let bounds = Rect::new(0.0, 0.0, 1280.0, 720.0);

        let mut app = SlideTestApp {
            snap,
            state: SlideViewportState::default(),
            commands: Vec::new(),
            last_actions: SlideViewportActions::default(),
            saw_handoff: false,
            saw_return: false,
        };
        let t0 = Instant::now();
        let cmds = app.state.begin_slide_in(peer.clone(), Edge::Right, bounds, 0, t0);
        let req_id = cmds
            .iter()
            .find_map(|c| match c {
                UiCommand::StartUspStream { request_id, .. } => Some(*request_id),
                _ => None,
            })
            .expect("begin_slide_in must start USP stream");
        assert!(app.state.set_local_snapshot(
            160,
            90,
            Arc::from(vec![0xCC; 160 * 90 * 4])
        ));
        app.state
            .on_usp_started(req_id, 21, &peer, UspStreamMode::HybridAdaptive);
        // Portrait mobile aspect ratio (180x390) on landscape 1280x720 host -> rounded phone card.
        app.state.on_usp_frame(make_frame(peer, req_id, 21, 180, 390));

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(1280.0, 720.0, 1.0).unwrap();

        // Mid-slide dual-pane frame renders cleanly without panics or out-of-bounds failures.
        app.state.anim_t = 0.45;
        app.state.last_frame_at = Instant::now();
        ctx.frame(&mut surface, &mut app);
        assert!(!app.last_actions.close_viewport);

        // Settle into Active state -> portrait mobile screen stays centered & strictly inside 1280x720.
        app.state.phase = SlidePhase::Active;
        app.state.anim_t = 1.0;
        app.state.last_frame_at = Instant::now();
        ctx.frame(&mut surface, &mut app);

        let img_rect = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("iphone 远端实时画面"))
            .and_then(|(_, n)| n.bounds())
            .expect("missing portrait remote screen image");
        let img_w = img_rect.x1 - img_rect.x0;
        let img_h = img_rect.y1 - img_rect.y0;
        assert!(
            img_w < img_h,
            "portrait mobile frame must stay portrait: {img_rect:?}"
        );
        // Centered horizontally inside 1280px host with generous ambient backdrop around phone card.
        let center_x = img_rect.x0.midpoint(img_rect.x1);
        assert!(
            (center_x - 640.0).abs() < 4.0,
            "portrait card must be centered horizontally: {center_x}"
        );
        assert!(img_rect.y0 > 20.0 && img_rect.y1 < 700.0);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn auto_hiding_hud_capsule_popover_bounds_and_window_handoff() {
        let monitors = vec![
            MonitorRect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
            MonitorRect {
                x: 2560,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        let snap = make_peer_snap("win-work", "办公 Windows", Platform::Windows, monitors);
        let peer = UiTarget::Peer("win-work".into());
        let bounds = Rect::new(0.0, 0.0, 1280.0, 720.0);

        let mut app = SlideTestApp {
            snap,
            state: SlideViewportState::default(),
            commands: Vec::new(),
            last_actions: SlideViewportActions::default(),
            saw_handoff: false,
            saw_return: false,
        };
        let cmds = app
            .state
            .begin_slide_in(peer.clone(), Edge::Left, bounds, 0, Instant::now());
        let req_id = cmds
            .iter()
            .find_map(|c| match c {
                UiCommand::StartUspStream { request_id, .. } => Some(*request_id),
                _ => None,
            })
            .unwrap();
        app.state
            .on_usp_started(req_id, 88, &peer, UspStreamMode::HybridAdaptive);
        app.state
            .on_usp_frame(make_frame(peer.clone(), req_id, 88, 320, 180));
        app.state.phase = SlidePhase::Active;
        app.state.anim_t = 1.0;

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(1280.0, 720.0, 1.0).unwrap();

        // 1. Pointer in center of screen -> HUD stays hidden.
        ctx.input.pointer = Some((640.0, 400.0));
        ctx.frame(&mut surface, &mut app);
        assert!(!app.state.hud_revealed);
        assert!(
            !ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("切为窗口")),
            "HUD capsule must stay hidden until pointer enters top-center hotzone"
        );

        // 2. Move pointer into top-center hotzone -> HUD reveals smoothly with all controls in bounds!
        ctx.input.pointer = Some((640.0, 6.0));
        app.state.hud_reveal_t = 1.0;
        for _ in 0..3 {
            ctx.frame(&mut surface, &mut app);
        }
        assert!(app.state.hud_revealed);

        let nodes = ctx.accessibility().nodes;
        for label in [
            "主屏 2560×1440",
            "控制",
            "仅看",
            "声音",
            "60 fps · 1.1 ms",
            "文本输入",
            "快捷键",
            "切为窗口",
            "返回本机",
        ] {
            let rect = nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label) || n.value() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("missing HUD capsule control {label:?}"));
            assert!(
                rect.x0 >= 0.0 && rect.x1 <= 1280.0 && rect.y0 >= 0.0 && rect.y1 <= 100.0,
                "HUD control {label:?} out of top capsule bounds: {rect:?}"
            );
        }

        // 3. Click telemetry pill -> quality/mode/resolution/FEC popover opens within bounds!
        click_label(&mut ctx, &mut surface, &mut app, "60 fps · 1.1 ms");
        assert!(app.state.popover_open);
        let pop_nodes = ctx.accessibility().nodes;
        for label in ["混合自适应", "极速视频", "锐利办公", "原生 4K", "刷新单帧"] {
            let rect = pop_nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("missing slide popover item {label:?}"));
            assert!(
                rect.x0 >= 0.0 && rect.x1 <= 1280.0 && rect.y0 >= 0.0 && rect.y1 <= 720.0,
                "slide popover item {label:?} out of bounds: {rect:?}"
            );
        }

        // Dismiss popover by clicking telemetry pill again, then test 「切为窗口」 handoff!
        click_label(&mut ctx, &mut surface, &mut app, "60 fps · 1.1 ms");
        click_label(&mut ctx, &mut surface, &mut app, "切为窗口");
        assert!(app.saw_handoff);

        let mut standalone_viewer = RemoteViewerState::default();
        let handoff_cmds = app.state.handoff_to_viewer(&mut standalone_viewer);
        assert!(
            !handoff_cmds
                .iter()
                .any(|c| matches!(c, UiCommand::StopUspStream { .. })),
            "handoff to standalone window must keep live USP stream alive"
        );
        assert_eq!(standalone_viewer.target, Some(peer.clone()));
        assert_eq!(standalone_viewer.active_stream_session_id, Some(88));
        assert_eq!(standalone_viewer.stream_status, UspStreamStatus::Streaming);
        assert!(standalone_viewer.last_frame.is_some());
        assert_eq!(app.state.phase, SlidePhase::Hidden);

        // 4. Test 「返回本机」 button triggers SlidingOut + EmergencyEscape.
        app.saw_return = false;
        app.commands.clear();
        app.state
            .begin_slide_in(peer, Edge::Left, bounds, 0, Instant::now());
        app.state.phase = SlidePhase::Active;
        app.state.anim_t = 1.0;
        app.state.hud_revealed = true;
        app.state.hud_reveal_t = 1.0;
        ctx.input.pointer = Some((640.0, 6.0));
        ctx.frame(&mut surface, &mut app);
        click_label(&mut ctx, &mut surface, &mut app, "返回本机");
        assert!(app.saw_return);
        assert_eq!(app.state.phase, SlidePhase::SlidingOut);
        assert!(
            app.commands
                .iter()
                .any(|c| matches!(c, UiCommand::EmergencyEscape))
        );
    }

    #[test]
    fn edge_glow_window_bounds_and_auto_close() {
        struct GlowApp {
            state: EdgeGlowState,
            closed: bool,
        }
        impl cpui::App for GlowApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                render_edge_glow_window(ui, &mut self.state, &mut self.closed);
            }
        }

        let monitor = Rect::new(100.0, 50.0, 1440.0, 900.0);
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            let r = compute_edge_glow_window_bounds(edge, monitor);
            match edge {
                Edge::Left => assert_eq!(r, Rect::new(100.0, 50.0, 12.0, 900.0)),
                Edge::Right => assert_eq!(r, Rect::new(1528.0, 50.0, 12.0, 900.0)),
                Edge::Top => assert_eq!(r, Rect::new(100.0, 50.0, 1440.0, 12.0)),
                Edge::Bottom => assert_eq!(r, Rect::new(100.0, 938.0, 1440.0, 12.0)),
            }

            let mut app = GlowApp {
                state: EdgeGlowState {
                    edge,
                    progress: 0.65,
                    monitor_bounds: monitor,
                    monitor_index: 0,
                    placed: false,
                },
                closed: false,
            };
            let mut ctx = cpui::Context::new(crate::unbezel_theme());
            let mut surface = cpui::Offscreen::new(r.w, r.h, 1.0).unwrap();
            ctx.frame(&mut surface, &mut app);
            assert!(!app.closed);

            app.state.progress = 0.0;
            ctx.frame(&mut surface, &mut app);
            assert!(app.closed, "zero progress must close edge glow window");
        }
    }

    #[test]
    fn return_edge_dwell_enforces_anti_bounce_and_respects_relative_lock() {
        let peer = UiTarget::Peer("win-pc".into());
        let bounds = Rect::new(-1920.0, 0.0, 1920.0, 1080.0);
        let t0 = Instant::now();
        let mut st = SlideViewportState::default();
        let _ = st.begin_slide_in(peer, Edge::Right, bounds, 0, t0);
        st.phase = SlidePhase::Active;
        st.anim_t = 1.0;

        // 1. Immediately after entry near Left (return edge = Right.opposite()), dwelling at x=1
        //    must NOT trigger return until pointer first moves > 24 px inward (anti-bounce).
        assert!(!st.return_edge_armed);
        assert_eq!(
            st.update_return_edge_dwell(t0 + Duration::from_millis(200), Some((1.0, 500.0)), 1920.0, 1080.0),
            (false, None)
        );
        assert!(!st.return_edge_armed);

        // 2. Moving > 24 px inward arms return-edge detection cleanly.
        assert_eq!(
            st.update_return_edge_dwell(t0 + Duration::from_millis(220), Some((40.0, 500.0)), 1920.0, 1080.0),
            (false, None)
        );
        assert!(st.return_edge_armed);

        // 3. Returning within <= 3 px of Left starts dwell timer; < 110 ms returns remaining delay.
        let t_dwell = t0 + Duration::from_millis(300);
        let (trig1, rem1) = st.update_return_edge_dwell(t_dwell, Some((2.0, 500.0)), 1920.0, 1080.0);
        assert!(!trig1);
        assert!(rem1.is_some());

        let (trig2, rem2) = st.update_return_edge_dwell(
            t_dwell + Duration::from_millis(70),
            Some((1.0, 500.0)),
            1920.0,
            1080.0,
        );
        assert!(!trig2);
        assert!(rem2.is_some());

        // 4. Relative pointer lock suppresses return-edge dwell completely.
        st.viewer.relative_pointer_lock = true;
        assert_eq!(
            st.update_return_edge_dwell(
                t_dwell + Duration::from_millis(150),
                Some((0.0, 500.0)),
                1920.0,
                1080.0,
            ),
            (false, None)
        );
        st.viewer.relative_pointer_lock = false;

        // 5. After unlocking, fresh dwell of >= 110 ms at <= 3 px triggers return_to_local.
        let t_dwell2 = t0 + Duration::from_millis(500);
        let (trig3, _) = st.update_return_edge_dwell(t_dwell2, Some((0.0, 500.0)), 1920.0, 1080.0);
        assert!(!trig3);
        let (trig4, rem4) = st.update_return_edge_dwell(
            t_dwell2 + Duration::from_millis(115),
            Some((0.0, 500.0)),
            1920.0,
            1080.0,
        );
        assert!(trig4, "110ms dwell at edge.opposite() after arming must trigger return");
        assert!(rem4.is_none());
    }

    #[test]
    fn resolve_logical_monitor_bounds_preserves_negative_secondary_origin() {
        let left_monitor = Rect::new(-1920.0, -120.0, 1920.0, 1080.0);
        let primary = Rect::new(0.0, 0.0, 2560.0, 1440.0);
        let fallback = Rect::new(0.0, 0.0, 1440.0, 900.0);
        assert_eq!(
            resolve_logical_monitor_bounds(&[left_monitor, primary], 0, fallback),
            left_monitor
        );
        assert_eq!(
            resolve_logical_monitor_bounds(&[left_monitor, primary], 1, fallback),
            primary
        );
        // Edge glow on negative-origin secondary monitor computes exact signed strip bounds.
        let right_glow = compute_edge_glow_window_bounds(Edge::Right, left_monitor);
        assert_eq!(right_glow, Rect::new(-12.0, -120.0, 12.0, 1080.0));
        assert_eq!(
            resolve_logical_monitor_bounds(&[], 0, fallback),
            fallback
        );
    }

    #[test]
    fn phone_drawer_bounds_all_edges_and_orientation_fit() {
        let monitor = Rect::new(-1920.0, 0.0, 1920.0, 1080.0);

        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            let portrait = compute_phone_drawer_window_bounds(edge, monitor, 0.45, 0.75);
            assert!(
                portrait.w >= 360.0 && portrait.w <= 460.0,
                "portrait drawer width should stay compact on {edge:?}: {portrait:?}"
            );
            assert!(
                portrait.h >= 560.0 && portrait.h <= 860.0,
                "portrait drawer height should stay ergonomic on {edge:?}: {portrait:?}"
            );
            // Strictly inside monitor bounds and flush with docked edge so nudged cursor lands inside.
            assert!(portrait.x >= monitor.x && portrait.x + portrait.w <= monitor.x + monitor.w);
            assert!(portrait.y >= monitor.y && portrait.y + portrait.h <= monitor.y + monitor.h);
            match edge {
                Edge::Left => assert_eq!(portrait.x, monitor.x),
                Edge::Right => assert_eq!(portrait.x + portrait.w, monitor.x + monitor.w),
                Edge::Top => assert_eq!(portrait.y, monitor.y),
                Edge::Bottom => assert_eq!(portrait.y + portrait.h, monitor.y + monitor.h),
            }

            // Slide offset starts flush outside `edge` and finishes at `(0, 0)`.
            let (ox0, oy0) = compute_phone_drawer_slide_offset(edge, portrait.w, portrait.h, 0.0);
            match edge {
                Edge::Right => assert!((ox0 - portrait.w).abs() < 0.01 && oy0 == 0.0),
                Edge::Left => assert!((ox0 + portrait.w).abs() < 0.01 && oy0 == 0.0),
                Edge::Top => assert!(ox0 == 0.0 && (oy0 + portrait.h).abs() < 0.01),
                Edge::Bottom => assert!(ox0 == 0.0 && (oy0 - portrait.h).abs() < 0.01),
            }
            assert_eq!(
                compute_phone_drawer_slide_offset(edge, portrait.w, portrait.h, 1.0),
                (0.0, 0.0)
            );
        }

        // Rotated landscape phone (16:9 / 20:9) morphs wider than tall cleanly.
        let landscape = compute_phone_drawer_window_bounds(Edge::Right, monitor, 1.9, 0.5);
        assert!(
            landscape.w > landscape.h,
            "rotated landscape phone drawer should be wider than tall: {landscape:?}"
        );
        assert_eq!(landscape.x + landscape.w, monitor.x + monitor.w);
    }

    #[test]
    fn phone_drawer_auto_collapse_respects_enter_grace_leave_grace_pin_and_overlays() {
        let mut st = SlideViewportState::default();
        let t0 = Instant::now();
        let bounds = Rect::new(0.0, 0.0, 1440.0, 900.0);
        let _ = st.begin_slide_in(UiTarget::Peer("pixel".into()), Edge::Right, bounds, 0, t0);
        st.configure_presentation(SlidePresentation::PhoneDrawer, 0.45, 0.5, t0);
        st.phase = SlidePhase::Active;
        st.anim_t = 1.0;

        // 1. Before cursor enters drawer, waits PHONE_DRAWER_ENTER_GRACE (650 ms).
        let (col, rem) =
            st.update_phone_drawer_auto_collapse(t0 + Duration::from_millis(200), Some(false));
        assert!(!col);
        assert!(rem.is_some());

        // 2. Cursor enters drawer -> resets leave timer and marks pointer seen.
        assert_eq!(
            st.update_phone_drawer_auto_collapse(t0 + Duration::from_millis(250), Some(true)),
            (false, None)
        );
        assert!(st.drawer_pointer_seen);

        // 3. Cursor leaves drawer -> starts 380 ms leave grace, collapses after >= 380 ms.
        let t_leave = t0 + Duration::from_millis(300);
        let (col1, rem1) = st.update_phone_drawer_auto_collapse(t_leave, Some(false));
        assert!(!col1);
        assert!(rem1.is_some());

        // Pinning suppresses auto-collapse completely.
        st.phone_pinned = true;
        assert_eq!(
            st.update_phone_drawer_auto_collapse(t_leave + Duration::from_millis(500), Some(false)),
            (false, None)
        );
        st.phone_pinned = false;

        // Open IME or active drag suppresses auto-collapse cleanly.
        st.viewer.ime_open = true;
        assert_eq!(
            st.update_phone_drawer_auto_collapse(t_leave + Duration::from_millis(500), Some(false)),
            (false, None)
        );
        st.viewer.ime_open = false;

        // Unpinned & clean: fresh 380 ms leave collapses smoothly.
        let t_leave2 = t0 + Duration::from_secs(1);
        let (c_start, _) = st.update_phone_drawer_auto_collapse(t_leave2, Some(false));
        assert!(!c_start);
        let (c_done, rem_done) = st.update_phone_drawer_auto_collapse(
            t_leave2 + PHONE_DRAWER_LEAVE_GRACE + Duration::from_millis(10),
            Some(false),
        );
        assert!(c_done, "unpinned PhoneDrawer must collapse after leave grace");
        assert!(rem_done.is_none());
    }

    #[test]
    fn phone_drawer_offscreen_render_nav_bar_pin_and_handoff() {
        use unbezel_proto::{AgentUiAction, DeviceGlobalAction};

        let snap = make_peer_snap("pixel-9", "Pixel 9", Platform::Android, Vec::new());
        let peer = UiTarget::Peer("pixel-9".into());
        let monitor = Rect::new(0.0, 0.0, 1440.0, 900.0);
        let t0 = Instant::now();

        let mut app = SlideTestApp {
            snap,
            state: SlideViewportState::default(),
            commands: Vec::new(),
            last_actions: SlideViewportActions::default(),
            saw_handoff: false,
            saw_return: false,
        };
        let cmds = app
            .state
            .begin_slide_in(peer.clone(), Edge::Right, monitor, 0, t0);
        app.state
            .configure_presentation(SlidePresentation::PhoneDrawer, 0.45, 0.5, t0);
        let req_id = cmds
            .iter()
            .find_map(|c| match c {
                UiCommand::StartUspStream { request_id, .. } => Some(*request_id),
                _ => None,
            })
            .unwrap();
        app.state
            .on_usp_started(req_id, 55, &peer, UspStreamMode::HybridAdaptive);
        app.state
            .on_usp_frame(make_frame(peer.clone(), req_id, 55, 180, 400));
        app.state.phase = SlidePhase::Active;
        app.state.anim_t = 1.0;

        let drawer = app.state.window_bounds();
        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(drawer.w, drawer.h, 1.0).unwrap();
        for _ in 0..2 {
            ctx.frame(&mut surface, &mut app);
        }

        let nodes = ctx.accessibility().nodes;
        for label in [
            "固定",
            "切为窗口",
            "收起",
            "返回",
            "主页",
            "最近任务",
            "通知栏",
            "亮屏",
            "锁屏",
            "文本输入",
        ] {
            let rect = nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("missing PhoneDrawer control {label:?}"));
            assert!(
                rect.x0 >= 0.0
                    && rect.x1 <= f64::from(drawer.w) + 0.5
                    && rect.y0 >= 0.0
                    && rect.y1 <= f64::from(drawer.h) + 0.5,
                "PhoneDrawer control {label:?} out of bounds {drawer:?}: {rect:?}"
            );
        }

        // Click bottom Android Home button -> emits UiCommand::RemoteUiAction(Home).
        app.commands.clear();
        click_label(&mut ctx, &mut surface, &mut app, "主页");
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::RemoteUiAction {
                target: UiTarget::Peer(id),
                action: AgentUiAction::GlobalAction { action: DeviceGlobalAction::Home },
                ..
            } if id == "pixel-9"
        )));

        // Click Pin button -> pins drawer.
        assert!(!app.state.phone_pinned);
        click_label(&mut ctx, &mut surface, &mut app, "固定");
        assert!(app.state.phone_pinned);

        // Click 「切为窗口」 -> hands off cleanly to standalone always-on-top phone window!
        click_label(&mut ctx, &mut surface, &mut app, "切为窗口");
        assert!(app.saw_handoff);
        let mut standalone = RemoteViewerState::default();
        let handoff_cmds = app.state.handoff_to_viewer(&mut standalone);
        assert!(
            !handoff_cmds
                .iter()
                .any(|c| matches!(c, UiCommand::StopUspStream { .. }))
        );
        assert!(standalone.always_on_top);
        assert_eq!(standalone.active_stream_session_id, Some(55));
        assert_eq!(app.state.presentation, SlidePresentation::FullDisplay);
    }

    #[test]
    fn phone_drawer_keep_warm_parks_stream_and_reopens_with_zero_cold_start() {
        let peer = UiTarget::Peer("pixel-9".into());
        let monitor = Rect::new(0.0, 0.0, 1440.0, 900.0);
        let t0 = Instant::now();
        let mut st = SlideViewportState::default();

        let _ = st.begin_slide_in_with_hub_stream(peer.clone(), Edge::Right, monitor, 0, t0);
        st.configure_presentation(SlidePresentation::PhoneDrawer, 0.45, 0.5, t0);
        st.on_usp_started(
            unbezel_runtime::USP_PREWARM_REQUEST_ID,
            91,
            &peer,
            UspStreamMode::UltraLowLatencyVideo,
        );
        st.on_usp_frame(make_frame(
            peer.clone(),
            unbezel_runtime::USP_PREWARM_REQUEST_ID,
            91,
            576,
            1280,
        ));
        st.phase = SlidePhase::Active;
        st.anim_t = 1.0;

        // Auto-collapse parks the stream in keep-warm standby without stopping USP.
        let park_cmds = st.park_hidden_keep_warm();
        assert!(!st.is_visible());
        assert_eq!(st.parked_peer_id(), Some("pixel-9"));
        assert!(st.viewer.last_frame.is_some());
        assert!(park_cmds.iter().any(|c| matches!(
            c,
            UiCommand::ParkSlideStreamKeepWarm {
                session_id: 91,
                timeout_ms: PHONE_DRAWER_KEEP_WARM_MS,
            }
        )));
        assert!(!park_cmds.iter().any(|c| matches!(c, UiCommand::StopUspStream { .. })));

        // Re-entering the edge reuses the parked live stream + frame immediately (0ms prewarm hit).
        let reopen_cmds = st.begin_slide_in_with_hub_stream(
            peer,
            Edge::Right,
            monitor,
            0,
            t0 + Duration::from_secs(2),
        );
        assert!(st.is_visible());
        assert_eq!(st.viewer.active_stream_session_id, Some(91));
        assert!(st.viewer.last_frame.is_some());
        assert!(!reopen_cmds.iter().any(|c| matches!(c, UiCommand::StartUspStream { .. })));
    }
}
