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
    Bitmap, Color, ColorStop, CursorIcon, GradientShape, IconName, Key, Options, Painter, Rect,
    Sizing, Style, Theme, Ui, Window,
};
use unbezel_proto::Edge;

use crate::a_card_shadow;
use crate::backend::{UiCommand, UiTarget, UspUiCursor, UspUiFrame};
use crate::remote_viewer::{
    PHONE_NAV_BAR_HEIGHT, RemoteTransitionPhase, RemoteViewerState, STAGE_BACKDROP_HEX,
    UspStreamStatus, build_display_options, clear_unfocused_remote_window_passthrough,
    handle_remote_file_drop, phone_target_aspect, render_audio_toggle_button,
    render_control_mode_segmented, render_floating_ime_pill, render_hotkeys_menu_button,
    render_ime_toggle_button, render_phone_nav_bar, render_remote_frame_stage,
    render_stage_top_banners, render_telemetry_quality_popover,
    sync_remembered_adaptive_display_profile, sync_remote_window_keyboard_passthrough,
    target_monitors_for,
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
/// Pre-warm dwell duration when dragging OS files onto a slide-in portal edge (~180 ms).
pub(crate) const DRAG_EDGE_SLIDE_DWELL: Duration = Duration::from_millis(180);
/// Thickness of the transparent edge-preheat glow strip window (4 px core + 8 px soft aura).
const EDGE_GLOW_STRIP_THICKNESS: f32 = 12.0;
/// Expanded click-through width on Left/Right edges when showing the frosted `→ 设备名` pill.
const EDGE_GLOW_PILL_STRIP_W: f32 = 256.0;
/// Expanded click-through height on Top/Bottom edges when showing the frosted `→ 设备名` pill.
const EDGE_GLOW_PILL_STRIP_H: f32 = 52.0;
/// Core width/height of the glowing cobalt edge bar (logical px).
const EDGE_GLOW_CORE_PX: f32 = 4.0;
/// Height of the top-center floating HUD capsule.
const HUD_CAPSULE_H: f32 = 46.0;
/// Top inset of the revealed floating HUD capsule.
const HUD_CAPSULE_TOP: f32 = 12.0;
/// Display TTL of the cobalt exit return light strip offered on the adjacent monitor (3 s).
pub(crate) const RETURN_STRIP_TTL: Duration = Duration::from_secs(3);
/// Smooth fade-out duration at the tail of [`RETURN_STRIP_TTL`] when not highlighted.
const RETURN_STRIP_FADE_OUT: Duration = Duration::from_millis(220);
/// Minimum grace remaining after leaving the proximity highlight zone so minor jitter doesn't vanish abruptly.
const RETURN_STRIP_LEAVE_GRACE: Duration = Duration::from_millis(1_000);
/// Brief proximity dwell before expanding the clickable frosted pill beside the blue light strip.
pub(crate) const RETURN_STRIP_EXPAND_DWELL: Duration = Duration::from_millis(110);
/// Brief initial settle window right after crossing B -> A so fast travel into A keeps the light strip sleek
/// instead of flashing the expanded pill directly under the passing cursor.
const RETURN_STRIP_INITIAL_SETTLE: Duration = Duration::from_millis(120);
/// Highlight transition duration (seconds) for the exit return light strip.
const RETURN_STRIP_HIGHLIGHT_SECS: f32 = 0.12;
/// Length of the clickable cobalt exit return light strip along the exit edge (logical px).
const RETURN_STRIP_SPAN_PX: f32 = 220.0;
/// Thin idle window thickness of the cobalt exit return light strip (logical px).
const RETURN_STRIP_IDLE_THICK_PX: f32 = 22.0;
/// Expanded window width on Left/Right edges when the frosted `收起 设备名` pill is visible.
const RETURN_STRIP_EXPANDED_W_PX: f32 = 168.0;
/// Expanded window height on Top/Bottom edges when the frosted `收起 设备名` pill is visible.
const RETURN_STRIP_EXPANDED_H_PX: f32 = 50.0;
/// Inward proximity distance from the exit edge on the neighbor monitor that triggers highlight & pauses TTL.
pub(crate) const RETURN_STRIP_PROXIMITY_INWARD_PX: f32 = 56.0;
/// Extra perpendicular halo margin along the strip span for comfortable approach detection.
const RETURN_STRIP_PROXIMITY_MARGIN_PX: f32 = 32.0;
/// Distance from a viewport edge within which crossing dwell accumulates (logical px).
const RETURN_EDGE_BAND_PX: f32 = 3.0;
/// Inward travel required away from `entry_edge` before outer-edge re-crossing arms (anti-bounce).
const RETURN_EDGE_ARM_INWARD_PX: f32 = 80.0;
/// Dwell duration at an outer edge required to return or chain to an adjacent slide peer.
const RETURN_EDGE_DWELL: Duration = Duration::from_millis(220);
/// Post-entry adaptation grace period before any outer-edge exit/chaining can trigger,
/// eliminating accidental reverse bounce-back immediately after crossing screens.
const POST_ENTRY_OUTER_EDGE_GRACE: Duration = Duration::from_millis(750);
/// Snappy dwell duration for crossing an internal monitor seam inside a multi-monitor remote host.
const INTERNAL_MONITOR_DWELL: Duration = Duration::from_millis(75);
/// Brief anti-bounce grace right after switching between two monitors on the same remote host.
const INTERNAL_MONITOR_SWITCH_GRACE: Duration = Duration::from_millis(320);
/// Inward travel required away from `entry_edge` after an internal remote monitor switch.
const INTERNAL_MONITOR_ARM_INWARD_PX: f32 = 40.0;
/// Corner guard (logical px) on outer slide edges so clicking top-right `X` close buttons,
/// notification trays, or top-left window icons never triggers accidental slide-out or chaining.
const OUTER_EDGE_CORNER_GUARD_PX: f32 = 56.0;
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
/// Spacing between bounded macOS Fullscreen Space elevation retries (covers CPUI pre-reveal
/// frame 0 and in-flight Space transitions without hammering `AppKit` every frame).
#[cfg(any(target_os = "macos", test))]
const MAC_ELEVATE_RETRY_INTERVAL: Duration = Duration::from_millis(50);
/// Maximum bounded macOS elevation attempts per viewport reveal / monitor geometry change (~1 s).
#[cfg(any(target_os = "macos", test))]
const MAC_ELEVATE_MAX_ATTEMPTS: u8 = 20;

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

/// Per-monitor borderless slide viewport window identifier (`unbezel_slide_viewport_{monitor_index}`).
pub(crate) fn slide_viewport_window_for(monitor_index: usize) -> Window {
    Window::named(format!("unbezel_slide_viewport_{monitor_index}"))
}

/// Unique OS window title per monitor index & presentation so macOS `elevate_window_above_dock`
/// elevates each concurrent slide viewport to its own monitor frame without clobbering siblings.
pub(crate) fn slide_viewport_window_title(
    monitor_index: usize,
    presentation: SlidePresentation,
) -> String {
    match presentation {
        SlidePresentation::FullDisplay => {
            if monitor_index == 0 {
                "Unbezel 虚拟滑屏".to_owned()
            } else {
                format!("Unbezel 虚拟滑屏 ({})", monitor_index + 1)
            }
        }
        SlidePresentation::PhoneDrawer => {
            if monitor_index == 0 {
                "Unbezel 手机小窗".to_owned()
            } else {
                format!("Unbezel 手机小窗 ({})", monitor_index + 1)
            }
        }
    }
}

pub(crate) fn edge_glow_window() -> Window {
    Window::named("unbezel_slide_edge_glow")
}

/// Window creation options for the borderless slide-in viewport (`FullDisplay` or `PhoneDrawer`).
pub(crate) fn slide_viewport_window_options(
    monitor_index: usize,
    bounds: Rect,
    presentation: SlidePresentation,
) -> Options {
    let title = slide_viewport_window_title(monitor_index, presentation);
    let (min_w, min_h) = match presentation {
        SlidePresentation::FullDisplay => (640.0, 400.0),
        SlidePresentation::PhoneDrawer => (320.0, 420.0),
    };
    let w = bounds.w.max(min_w);
    let h = bounds.h.max(min_h);
    crate::desktop_window(&title)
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

/// Computes the click-through edge glow window bounds, expanding inward to house the frosted
/// `→ 设备名` target pill when `has_label` is true.
pub(crate) fn compute_edge_glow_portal_window_bounds(
    edge: Edge,
    monitor_bounds: Rect,
    has_label: bool,
) -> Rect {
    if !has_label {
        return compute_edge_glow_window_bounds(edge, monitor_bounds);
    }
    let w = monitor_bounds.w.max(640.0);
    let h = monitor_bounds.h.max(400.0);
    let pw = EDGE_GLOW_PILL_STRIP_W.min(w);
    let ph = EDGE_GLOW_PILL_STRIP_H.min(h);
    match edge {
        Edge::Left => Rect::new(monitor_bounds.x, monitor_bounds.y, pw, h),
        Edge::Right => Rect::new(monitor_bounds.x + w - pw, monitor_bounds.y, pw, h),
        Edge::Top => Rect::new(monitor_bounds.x, monitor_bounds.y, w, ph),
        Edge::Bottom => Rect::new(monitor_bounds.x, monitor_bounds.y + h - ph, w, ph),
    }
}

/// Window creation options for the click-through edge-preheat glow bar.
#[cfg(test)]
pub(crate) fn edge_glow_window_options(edge: Edge, monitor_bounds: Rect) -> Options {
    edge_glow_portal_window_options(edge, monitor_bounds, false)
}

/// Window creation options for the click-through edge-preheat glow bar + optional target name pill.
pub(crate) fn edge_glow_portal_window_options(
    edge: Edge,
    monitor_bounds: Rect,
    has_label: bool,
) -> Options {
    let r = compute_edge_glow_portal_window_bounds(edge, monitor_bounds, has_label);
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

/// Returns whether the pointer actually overlaps the visible top-center HUD capsule (plus a tiny
/// `4 px` hit margin) rather than the much wider reveal/keep-alive hotzone, so clicks on remote
/// browser tabs or window titlebars to the left/right of the pill pass through untouched.
pub(crate) fn pointer_hits_hud_capsule(
    pointer: Option<(f32, f32)>,
    capsule_rect: Option<Rect>,
    win_w: f32,
) -> bool {
    const MARGIN: f32 = 4.0;
    let Some((px, py)) = pointer else {
        return false;
    };
    if let Some(rect) = capsule_rect {
        return px >= rect.x - MARGIN
            && px <= rect.x + rect.w + MARGIN
            && py >= rect.y - MARGIN
            && py <= rect.y + rect.h + MARGIN;
    }
    let center_x = win_w * 0.5;
    let half_w = (win_w * 0.25).clamp(160.0, 260.0);
    py >= (HUD_CAPSULE_TOP - MARGIN).max(0.0)
        && py <= HUD_CAPSULE_TOP + HUD_CAPSULE_H + MARGIN
        && (px - center_x).abs() <= half_w
}

/// Actions emitted by `render_slide_viewport_window` for `main.rs` window lifecycle orchestration.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SlideViewportActions {
    /// Slide-out finished (or target disconnected while hidden); `main.rs` should close the window.
    pub(crate) close_viewport: bool,
    /// User clicked **「切为窗口」**; `main.rs` should call `slide.handoff_to_viewer(&mut self.viewer)`
    /// and open/focus `viewer_window()` without reconnecting the live USP stream.
    pub(crate) handoff_to_window: bool,
    /// User clicked **「放回原屏」**; `main.rs` should keep remote physical focus active while
    /// smoothly dismissing the local viewport.
    pub(crate) demote_to_physical: bool,
    /// User explicitly requested **「返回本机」** (`Esc × 2` or HUD button).
    pub(crate) return_to_local: bool,
    /// User clicked **「重试」** on an on-demand connection or display wake error card.
    pub(crate) retry_connect: bool,
}

/// Returns whether local monitor `monitor_index`'s `edge` at `cursor_frac` touches an adjacent
/// local physical monitor (OS-internal seam), delegating to `unbezel-core`'s single source of truth.
pub(crate) fn is_local_edge_internal(
    snap: &AppSnapshot,
    monitor_index: usize,
    edge: Edge,
    cursor_frac: f32,
) -> bool {
    matches!(
        unbezel_runtime::classify_monitor_edge(
            &snap.local_monitors,
            monitor_index,
            edge,
            cursor_frac,
        ),
        unbezel_runtime::MonitorEdgeKind::OsInternal { .. }
    )
}

/// Returns whether `return_edge` of local monitor `monitor_index` is occupied by an adjacent local
/// physical monitor anywhere along the edge, delegating to `unbezel-core`.
pub(crate) fn is_local_return_edge_occupied(
    snap: &AppSnapshot,
    monitor_index: usize,
    return_edge: Edge,
) -> bool {
    unbezel_runtime::monitor_edge_has_adjacent(&snap.local_monitors, monitor_index, return_edge)
}

/// Computes the idle repaint polling interval when `ui.pointer()` is `None` in an active
/// `FullDisplay` slide viewport:
/// - `150 ms` when the OS global pointer is known to lie on a DIFFERENT local monitor (avoids
///   unnecessary 30 Hz background wakeups while the user works on another monitor).
/// - `32 ms` when the OS global pointer is still on this monitor (e.g. macOS Dock / Menu Bar) or
///   unavailable, keeping return-edge crossing responsive.
pub(crate) fn idle_edge_poll_interval(
    pointer: Option<(f32, f32)>,
    global_pointer: Option<(f32, f32)>,
    monitor_bounds: Rect,
) -> Option<Duration> {
    if pointer.is_some() {
        return None;
    }
    if let Some((gx, gy)) = global_pointer
        && monitor_bounds.w >= 320.0
        && monitor_bounds.h >= 240.0
    {
        let tol = 2.0;
        let on_this_monitor = gx >= monitor_bounds.x - tol
            && gx <= monitor_bounds.x + monitor_bounds.w + tol
            && gy >= monitor_bounds.y - tol
            && gy <= monitor_bounds.y + monitor_bounds.h + tol;
        if !on_this_monitor {
            return Some(Duration::from_millis(150));
        }
    }
    Some(Duration::from_millis(32))
}

/// Best-effort lookup of which local OS monitor currently contains the global pointer (used when
/// selecting the target monitor for manual remote workspace entry).
pub(crate) fn current_pointer_monitor_index(local_os_monitors: &[Rect]) -> Option<usize> {
    #[cfg(all(windows, not(test)))]
    {
        let _ = local_os_monitors;
        unbezel_platform::win::pointer_on_monitor().map(|(idx, _, _)| idx)
    }
    #[cfg(all(target_os = "macos", not(test)))]
    {
        let (gx, gy) = unbezel_platform::mac::global_pointer_position()?;
        let tol = 2.0;
        local_os_monitors.iter().position(|b| {
            gx >= b.x - tol && gx <= b.x + b.w + tol && gy >= b.y - tol && gy <= b.y + b.h + tol
        })
    }
    #[cfg(any(test, not(any(windows, target_os = "macos"))))]
    {
        let _ = local_os_monitors;
        None
    }
}

/// Classifies the active edge dwell so the viewport renders the right feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingSlideEdgeKind {
    InternalMonitor,
    NormalReturn,
    ChainPeer,
}

/// Spatial edge-crossing action detected while inside an active full-display `SlideScreen`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum SlideEdgeAction {
    /// Cross an internal monitor seam inside the same multi-monitor remote host (e.g. Windows Display 1 <-> 2).
    SwitchMonitor {
        next_index: u32,
        push_edge: Edge,
        mapped_frac: f32,
    },
    /// Push an outer boundary of the active remote host (stepping back along the slide stack or
    /// chaining forward into another same-side `SlideScreen` peer).
    CrossOuterEdge {
        push_edge: Edge,
        cursor_frac: f32,
        /// `true` when this crossing steps back along the slide stack (`NormalReturn`), `false`
        /// when it chains forward into another peer (`ChainPeer`).
        is_return: bool,
    },
}

/// State for the borderless Edge Slide-In Viewport (`FullDisplay` or `PhoneDrawer`).
#[derive(Debug)]
pub(crate) struct SlideViewportState {
    pub(crate) phase: SlidePhase,
    pub(crate) presentation: SlidePresentation,
    pub(crate) target: Option<UiTarget>,
    /// Active slide animation direction (`travel_edge`: pane enters from `edge`).
    pub(crate) edge: Edge,
    /// Outer edge that steps back along the slide stack (`dock_edge.opposite()`).
    pub(crate) return_edge: Edge,
    /// `true` when `return_edge` touches an adjacent local physical monitor (OS-internal seam),
    /// so crossing back across that seam offers a clickable cobalt return strip on the neighbor.
    pub(crate) return_edge_occupied: bool,
    /// Viewport edge where the local cursor arrived on the most recent entry or monitor switch.
    pub(crate) entry_edge: Edge,
    /// `true` when stepping back via `return_edge` returns to a chained parent peer instead of local.
    pub(crate) has_chained_parent: bool,
    /// Chained parent peer IDs below the currently active peer on this monitor's slide stack
    /// (empty when returning goes straight back to the local host).
    pub(crate) chained_parents: Vec<String>,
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
    pub(crate) entered_at: Option<Instant>,
    pub(crate) monitor_switched_at: Option<Instant>,
    pub(crate) local_snapshot: Option<Bitmap>,
    pub(crate) hud_revealed: bool,
    pub(crate) hud_reveal_t: f32,
    pub(crate) hud_hide_at: Option<Instant>,
    pub(crate) last_hud_capsule_rect: Option<Rect>,
    pub(crate) popover_open: bool,
    pub(crate) ime_open: bool,
    pub(crate) hotkeys_open: bool,
    pub(crate) esc_last_pressed_at: Option<Instant>,
    pub(crate) return_edge_armed: bool,
    pub(crate) return_edge_dwell_since: Option<Instant>,
    pub(crate) pending_edge_push: Option<(Edge, Instant)>,
    pub(crate) pending_edge_kind: Option<PendingSlideEdgeKind>,
    pub(crate) pending_edge_cursor_frac: f32,
    pub(crate) pending_edge_progress: f32,
    pub(crate) placed: bool,
    pub(crate) mac_elevated: bool,
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub(crate) mac_elevate_attempts: u8,
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    pub(crate) mac_elevate_last_attempt_at: Option<Instant>,
    /// Tracks whether P1 Auto Audio Focus Follow is managing mute state for this slide session.
    pub(crate) audio_follow_active: bool,
    /// Set during lossless `"放回原屏"` slide-out so local viewport dismissal never emits
    /// `FocusDevice(local)` or `SetRemoteWindowControl { target: None }` (`FocusLeave`).
    pub(crate) demoting_to_physical: bool,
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
            return_edge: Edge::Left,
            return_edge_occupied: false,
            entry_edge: Edge::Left,
            has_chained_parent: false,
            chained_parents: Vec::new(),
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
            entered_at: None,
            monitor_switched_at: None,
            local_snapshot: None,
            hud_revealed: false,
            hud_reveal_t: 0.0,
            hud_hide_at: None,
            last_hud_capsule_rect: None,
            popover_open: false,
            ime_open: false,
            hotkeys_open: false,
            esc_last_pressed_at: None,
            return_edge_armed: false,
            return_edge_dwell_since: None,
            pending_edge_push: None,
            pending_edge_kind: None,
            pending_edge_cursor_frac: 0.5,
            pending_edge_progress: 0.0,
            placed: false,
            mac_elevated: false,
            mac_elevate_attempts: 0,
            mac_elevate_last_attempt_at: None,
            audio_follow_active: false,
            demoting_to_physical: false,
            viewer: RemoteViewerState::default(),
        }
    }
}

impl SlideViewportState {
    pub(crate) fn is_visible(&self) -> bool {
        self.phase != SlidePhase::Hidden
    }

    pub(crate) fn reset_mac_elevation(&mut self) {
        self.mac_elevated = false;
        self.mac_elevate_attempts = 0;
        self.mac_elevate_last_attempt_at = None;
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn should_attempt_mac_elevation(&self, now: Instant) -> bool {
        if self.mac_elevated || self.mac_elevate_attempts >= MAC_ELEVATE_MAX_ATTEMPTS {
            return false;
        }
        self.mac_elevate_last_attempt_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= MAC_ELEVATE_RETRY_INTERVAL)
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn record_mac_elevation_result(&mut self, succeeded: bool, now: Instant) {
        self.mac_elevate_last_attempt_at = Some(now);
        if succeeded {
            self.mac_elevated = true;
        } else {
            self.mac_elevate_attempts = self.mac_elevate_attempts.saturating_add(1);
        }
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn mac_elevation_retry_delay(&self, now: Instant) -> Option<Duration> {
        if self.mac_elevated || self.mac_elevate_attempts >= MAC_ELEVATE_MAX_ATTEMPTS {
            return None;
        }
        let Some(prev) = self.mac_elevate_last_attempt_at else {
            return Some(Duration::ZERO);
        };
        let elapsed = now.saturating_duration_since(prev);
        Some(MAC_ELEVATE_RETRY_INTERVAL.saturating_sub(elapsed))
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
        self.viewer.hide_mac_video_layer();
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

    fn attach_hub_prewarm_request(&mut self, needs_connect: bool, sync_display_from_hub: bool) {
        let peer_id = match self.target.as_ref() {
            Some(UiTarget::Peer(id)) => Some(id.as_str()),
            _ => None,
        };
        if !needs_connect
            && let Some(pid) = peer_id
            && let Some((req_id, prewarm_display)) =
                unbezel_runtime::hub::latest_usp_prewarm_request_for_peer(pid)
            && req_id > self.viewer.last_finished_hub_prewarm_request_id
        {
            if sync_display_from_hub {
                self.viewer.display_index = prewarm_display;
            }
            self.viewer.begin_hub_prewarm_attempt(req_id);
        } else {
            let min_req_id = unbezel_runtime::hub::peek_next_usp_prewarm_request_id().max(
                self.viewer
                    .last_finished_hub_prewarm_request_id
                    .saturating_add(1),
            );
            self.viewer.begin_pending_hub_prewarm_attempt(min_req_id);
        }
    }

    /// Attaches to the hub-initiated 0-RTT pre-warmed USP stream while pushing against a
    /// `SlideScreen` edge (`EdgeApproach` `progress >= 0.25`) without issuing a duplicate
    /// `StartUspStream` command.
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
        let hub_prewarm = match &target {
            UiTarget::Peer(pid) => unbezel_runtime::hub::latest_usp_prewarm_request_for_peer(pid),
            UiTarget::Local => None,
        };
        let mut cmds = Vec::new();
        if self.target.as_ref() != Some(&target) {
            cmds.extend(self.viewer.release_all_control_now());
            // Stop any outgoing peer's live/starting stream before switching targets so concurrent
            // multi-viewer runtime never leaks video/audio from the replaced peer.
            if let Some(stop_cmd) = self.viewer.stop_stream() {
                cmds.push(stop_cmd);
            }
            self.viewer.target = Some(target.clone());
            self.viewer.display_index = hub_prewarm.map_or(0, |(_, disp)| disp);
            self.viewer.control_enabled = matches!(target, UiTarget::Peer(_));
            self.viewer.auto_stream_pending = false;
            self.viewer.clear_frame_state();
            self.viewer.stream_status = UspStreamStatus::Idle;
            self.viewer.active_stream_session_id = None;
            self.target = Some(target);
        } else if self.viewer.is_usp_active()
            && unbezel_runtime::hub::is_usp_prewarm_request_id(self.viewer.active_stream_request_id)
            && let Some((latest_req_id, latest_display)) = hub_prewarm
            && latest_req_id > self.viewer.active_stream_request_id
        {
            // Hub superseded our previous pre-warm attempt (e.g. cursor moved along the edge onto
            // a different target monitor): cleanly drop the superseded pre-warm and adopt the new one.
            if let Some(prev_sid) = self.viewer.active_stream_session_id {
                self.viewer.clear_usp_viewer_presentation();
                self.viewer.active_stream_session_id = None;
                cmds.push(UiCommand::StopUspStream {
                    session_id: Some(prev_sid),
                });
            }
            self.viewer.display_index = latest_display;
            self.viewer.stream_status = UspStreamStatus::Idle;
            self.viewer.clear_frame_state();
        }
        if !self.viewer.is_usp_active() {
            self.attach_hub_prewarm_request(false, true);
        }
        cmds
    }

    /// Starts the 220 ms slide-in animation onto `monitor_bounds` from `edge` for `target`,
    /// adopting either an already-active stream (pre-warmed or handed off from the standalone
    /// viewer) or the hub-initiated pre-warm stream without sending a duplicate `StartUspStream`.
    #[cfg(test)]
    pub(crate) fn begin_slide_in_with_hub_stream(
        &mut self,
        target: UiTarget,
        edge: Edge,
        monitor_bounds: Rect,
        monitor_index: usize,
        now: Instant,
    ) -> Vec<UiCommand> {
        self.begin_slide_in_with_hub_stream_ex(
            target,
            edge,
            edge,
            0,
            false,
            false,
            false,
            monitor_bounds,
            monitor_index,
            now,
        )
    }

    /// Synchronizes `self.chained_parents` and `self.has_chained_parent` from the engine's
    /// authoritative `snap.slide_stacks[self.monitor_index]` whenever the top of that stack
    /// matches this viewport's current peer target.
    pub(crate) fn sync_authoritative_slide_stack(&mut self, snap: &AppSnapshot) {
        let Some(UiTarget::Peer(active_id)) = self.target.as_ref() else {
            return;
        };
        if let Some(stack) = snap.slide_stacks.get(&self.monitor_index)
            && stack.last().map(String::as_str) == Some(active_id.as_str())
        {
            self.chained_parents = stack[..stack.len().saturating_sub(1)].to_vec();
            self.has_chained_parent = !self.chained_parents.is_empty();
        }
    }

    fn effective_chained_parents<'a>(&'a self, snap: &'a AppSnapshot) -> (&'a [String], bool) {
        if let Some(active_id) = self.active_peer_id()
            && let Some(stack) = snap.slide_stacks.get(&self.monitor_index)
            && stack.last().map(String::as_str) == Some(active_id)
        {
            let parents = &stack[..stack.len().saturating_sub(1)];
            return (parents, !parents.is_empty());
        }
        (&self.chained_parents, self.has_chained_parent)
    }

    fn sync_hub_stream_for_slide_entry(
        &mut self,
        target: UiTarget,
        entry_display_index: u32,
        needs_connect: bool,
    ) -> (Vec<UiCommand>, bool) {
        let mut cmds = Vec::new();
        let same_target = self.target.as_ref() == Some(&target);
        let display_changed = self.viewer.display_index != entry_display_index;
        let hub_prewarm = match &target {
            UiTarget::Peer(pid) => unbezel_runtime::hub::latest_usp_prewarm_request_for_peer(pid),
            UiTarget::Local => None,
        };
        let active_req = self.viewer.active_stream_request_id;
        let active_is_hub_prewarm = self.viewer.is_usp_active()
            && unbezel_runtime::hub::is_usp_prewarm_request_id(active_req);
        let reusing_current_hub_prewarm = !needs_connect
            && active_is_hub_prewarm
            && hub_prewarm
                .is_some_and(|(id, disp)| id == active_req && disp == entry_display_index);
        let hub_prewarm_superseded = !needs_connect
            && active_is_hub_prewarm
            && hub_prewarm.is_some_and(|(id, _)| id > active_req);
        // Defense-in-depth: if a synchronous terminal failure (`UspStreamStopped(is_error: true)`)
        // for this exact `(request_id, display_index)` was already delivered before slide entry,
        // preserve `last_error` instead of overwriting it with an infinite pending `Starting`.
        let latest_hub_prewarm_already_failed = same_target
            && !needs_connect
            && !self.viewer.is_usp_active()
            && self.viewer.last_error.is_some()
            && hub_prewarm.is_some_and(|(id, disp)| {
                id == self.viewer.last_finished_hub_prewarm_request_id
                    && disp == entry_display_index
            });
        if !same_target {
            if self.is_visible()
                && let Some(ref outgoing) = self.viewer.last_frame
            {
                self.local_snapshot = outgoing
                    .bitmap_if_ready()
                    .cloned()
                    .or_else(|| self.viewer.last_cpu_bitmap.clone());
            }
            cmds.extend(self.viewer.release_all_control_now());
            // Stop the replaced/chained-from peer's stream explicitly so its 60fps decoder &
            // audio track do not keep running in the background under concurrent multi-viewers.
            if let Some(stop_cmd) = self.viewer.stop_stream() {
                cmds.push(stop_cmd);
            }
            self.viewer.target = Some(target.clone());
            self.viewer.display_index = entry_display_index;
            self.viewer.control_enabled = matches!(target, UiTarget::Peer(_));
            self.viewer.auto_stream_pending = false;
            self.viewer.user_muted_override = false;
            self.viewer.transition_phase = RemoteTransitionPhase::None;
            self.viewer.clear_frame_state();
            self.viewer.stream_status = UspStreamStatus::Idle;
            self.viewer.active_stream_session_id = None;
            self.target = Some(target);
        } else if reusing_current_hub_prewarm || latest_hub_prewarm_already_failed {
            self.viewer.display_index = entry_display_index;
        } else if display_changed || hub_prewarm_superseded {
            // Stop only an established prior display session (never a peer-wide cancel that could
            // race with the hub's newly started stream for the same peer).
            if let Some(prev_sid) = self.viewer.active_stream_session_id {
                self.viewer.clear_usp_viewer_presentation();
                self.viewer.active_stream_session_id = None;
                cmds.push(UiCommand::StopUspStream {
                    session_id: Some(prev_sid),
                });
            }
            self.viewer.display_index = entry_display_index;
            self.viewer.stream_status = UspStreamStatus::Idle;
            self.viewer.clear_frame_state();
        }
        if !self.viewer.is_usp_active() && !latest_hub_prewarm_already_failed {
            self.attach_hub_prewarm_request(needs_connect, false);
        }
        (cmds, same_target)
    }

    /// Extended hub-driven slide-in supporting multi-monitor entry display selection, occupied
    /// return edges, and chained peer-to-peer slide transitions where `travel_edge` may differ
    /// from the dock `edge`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_slide_in_with_hub_stream_ex(
        &mut self,
        target: UiTarget,
        dock_edge: Edge,
        travel_edge: Edge,
        entry_display_index: u32,
        has_chained_parent: bool,
        return_edge_occupied: bool,
        needs_connect: bool,
        monitor_bounds: Rect,
        monitor_index: usize,
        now: Instant,
    ) -> Vec<UiCommand> {
        let prev_peer_id = match self.target.as_ref() {
            Some(UiTarget::Peer(id)) => Some(id.clone()),
            _ => None,
        };
        let (cmds, same_target) =
            self.sync_hub_stream_for_slide_entry(target, entry_display_index, needs_connect);
        if !has_chained_parent {
            self.chained_parents.clear();
        } else if !same_target {
            let new_peer_id = match self.target.as_ref() {
                Some(UiTarget::Peer(id)) => Some(id.as_str()),
                _ => None,
            };
            if self.chained_parents.last().map(String::as_str) == new_peer_id {
                let _ = self.chained_parents.pop();
            } else if let Some(prev_id) = prev_peer_id {
                self.chained_parents.push(prev_id);
            }
        }
        self.edge = travel_edge;
        self.return_edge = dock_edge.opposite();
        self.return_edge_occupied = return_edge_occupied;
        self.entry_edge = travel_edge.opposite();
        self.has_chained_parent = has_chained_parent;
        self.monitor_bounds = monitor_bounds;
        self.monitor_index = monitor_index;
        self.last_frame_at = now;
        self.entered_at = Some(now);
        self.monitor_switched_at = None;
        if self.phase == SlidePhase::Hidden || !same_target {
            self.anim_t = 0.0;
            if self.phase == SlidePhase::Hidden {
                self.placed = false;
            }
        }
        self.phase = SlidePhase::SlidingIn;
        self.demoting_to_physical = false;
        self.hud_revealed = false;
        self.hud_reveal_t = 0.0;
        self.hud_hide_at = None;
        self.last_hud_capsule_rect = None;
        self.popover_open = false;
        self.hotkeys_open = false;
        self.ime_open = false;
        self.viewer.ime_open = false;
        self.viewer.bottom_input_focused = false;
        self.esc_last_pressed_at = None;
        self.return_edge_armed = false;
        self.return_edge_dwell_since = None;
        self.pending_edge_push = None;
        self.pending_edge_kind = None;
        self.pending_edge_cursor_frac = 0.5;
        self.pending_edge_progress = 0.0;
        self.drawer_opened_at = Some(now);
        self.drawer_pointer_seen = false;
        self.drawer_leave_since = None;
        if self.presentation == SlidePresentation::PhoneDrawer {
            self.drawer_window_bounds = compute_phone_drawer_window_bounds(
                dock_edge,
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
        self.return_edge = edge.opposite();
        self.return_edge_occupied = false;
        self.entry_edge = edge.opposite();
        self.has_chained_parent = false;
        self.chained_parents.clear();
        self.monitor_bounds = monitor_bounds;
        self.monitor_index = monitor_index;
        self.last_frame_at = now;
        self.entered_at = Some(now);
        self.monitor_switched_at = None;
        if self.phase == SlidePhase::Hidden {
            self.anim_t = 0.0;
            self.placed = false;
            self.reset_mac_elevation();
        }
        self.phase = SlidePhase::SlidingIn;
        self.demoting_to_physical = false;
        self.hud_revealed = false;
        self.hud_reveal_t = 0.0;
        self.hud_hide_at = None;
        self.last_hud_capsule_rect = None;
        self.popover_open = false;
        self.hotkeys_open = false;
        self.ime_open = false;
        self.viewer.ime_open = false;
        self.viewer.bottom_input_focused = false;
        self.esc_last_pressed_at = None;
        self.return_edge_armed = false;
        self.return_edge_dwell_since = None;
        self.pending_edge_push = None;
        self.pending_edge_kind = None;
        self.pending_edge_cursor_frac = 0.5;
        self.pending_edge_progress = 0.0;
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

    /// Opens the slide-in viewport immediately with a lightweight connecting or display-waking
    /// transition state (`正在接通工作区…` / `正在唤醒远端屏幕…`) before the first USP frame arrives.
    pub(crate) fn begin_connecting_or_waking(
        &mut self,
        target: UiTarget,
        phase: RemoteTransitionPhase,
        dock_edge: Edge,
        monitor_bounds: Rect,
        monitor_index: usize,
        now: Instant,
    ) -> Vec<UiCommand> {
        let mut cmds = Vec::new();
        let same_target = self.target.as_ref() == Some(&target);
        if !same_target {
            cmds.extend(self.viewer.release_all_control_now());
            if let Some(stop_cmd) = self.viewer.stop_stream() {
                cmds.push(stop_cmd);
            }
            self.viewer.target = Some(target.clone());
            self.viewer.display_index = 0;
            self.viewer.control_enabled = matches!(target, UiTarget::Peer(_));
            self.viewer.auto_stream_pending = false;
            self.viewer.user_muted_override = false;
            self.viewer.clear_frame_state();
            self.target = Some(target);
        }
        self.viewer.transition_phase = phase;
        self.viewer.last_error = None;
        self.edge = dock_edge;
        self.return_edge = dock_edge.opposite();
        self.return_edge_occupied = false;
        self.entry_edge = dock_edge.opposite();
        self.has_chained_parent = false;
        self.chained_parents.clear();
        self.monitor_bounds = monitor_bounds;
        self.monitor_index = monitor_index;
        self.last_frame_at = now;
        self.entered_at = Some(now);
        self.monitor_switched_at = None;
        if self.phase == SlidePhase::Hidden || !same_target {
            self.anim_t = 0.0;
            self.placed = false;
            self.reset_mac_elevation();
        }
        self.phase = SlidePhase::SlidingIn;
        self.demoting_to_physical = false;
        self.hud_revealed = false;
        self.hud_reveal_t = 0.0;
        self.hud_hide_at = None;
        self.last_hud_capsule_rect = None;
        self.popover_open = false;
        self.hotkeys_open = false;
        self.ime_open = false;
        self.viewer.ime_open = false;
        self.viewer.bottom_input_focused = false;
        self.esc_last_pressed_at = None;
        self.return_edge_armed = false;
        self.return_edge_dwell_since = None;
        self.pending_edge_push = None;
        self.pending_edge_kind = None;
        self.pending_edge_cursor_frac = 0.5;
        self.pending_edge_progress = 0.0;
        self.drawer_opened_at = Some(now);
        self.drawer_pointer_seen = false;
        self.drawer_leave_since = None;
        cmds
    }

    /// Seamlessly hands off a live USP stream from a standalone `RemoteViewerState` window back
    /// into full-screen slide-in or compact phone drawer (`切为滑入`) with zero reconnect.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handoff_from_viewer(
        &mut self,
        src: &mut RemoteViewerState,
        dock_edge: Edge,
        monitor_bounds: Rect,
        monitor_index: usize,
        presentation: SlidePresentation,
        phone_aspect: f32,
        anchor_frac: f32,
        now: Instant,
    ) -> Vec<UiCommand> {
        let cmds = src.handoff_stream_to(&mut self.viewer);
        self.target = self.viewer.target.clone();
        self.edge = dock_edge;
        self.return_edge = dock_edge.opposite();
        self.return_edge_occupied = false;
        self.entry_edge = dock_edge.opposite();
        self.has_chained_parent = false;
        self.chained_parents.clear();
        self.monitor_bounds = monitor_bounds;
        self.monitor_index = monitor_index;
        self.last_frame_at = now;
        self.entered_at = Some(now);
        self.monitor_switched_at = None;
        self.anim_t = 0.0;
        self.phase = SlidePhase::SlidingIn;
        self.demoting_to_physical = false;
        self.hud_revealed = false;
        self.hud_reveal_t = 0.0;
        self.hud_hide_at = None;
        self.last_hud_capsule_rect = None;
        self.popover_open = false;
        self.hotkeys_open = false;
        self.ime_open = false;
        self.viewer.ime_open = false;
        self.viewer.bottom_input_focused = false;
        self.esc_last_pressed_at = None;
        self.return_edge_armed = false;
        self.return_edge_dwell_since = None;
        self.pending_edge_push = None;
        self.pending_edge_kind = None;
        self.pending_edge_cursor_frac = 0.5;
        self.pending_edge_progress = 0.0;
        self.placed = false;
        self.reset_mac_elevation();
        self.configure_presentation(presentation, phone_aspect, anchor_frac, now);
        cmds
    }

    /// Applies P1 Auto Audio Focus Follow (`滑入时自动跟随声音`) for `FullDisplay` slide-in:
    /// - Entering (`entering == true`): unmutes remote audio unless the user manually muted it.
    /// - Exiting (`entering == false`): mutes outgoing remote audio so local sound takes over.
    ///
    /// Standalone windows and `PhoneDrawer` keep manual mute state untouched.
    pub(crate) fn apply_slide_audio_follow(
        &mut self,
        snap: &AppSnapshot,
        entering: bool,
    ) -> Option<UiCommand> {
        if self.presentation != SlidePresentation::FullDisplay
            || !snap.slide_audio_follow
            || !self.viewer.is_remote_target()
        {
            return None;
        }
        if entering {
            self.audio_follow_active = true;
            if self.viewer.user_muted_override {
                return None;
            }
            if self.viewer.audio_muted {
                self.viewer.audio_muted = false;
                if let Some(session_id) = self.viewer.active_stream_session_id {
                    return Some(UiCommand::SetUspAudioMuted {
                        session_id: Some(session_id),
                        muted: false,
                    });
                }
            }
        } else {
            self.audio_follow_active = false;
            if !self.viewer.audio_muted {
                self.viewer.audio_muted = true;
                if let Some(session_id) = self.viewer.active_stream_session_id {
                    return Some(UiCommand::SetUspAudioMuted {
                        session_id: Some(session_id),
                        muted: true,
                    });
                }
            }
        }
        None
    }

    /// Starts the 190 ms slide-out animation back to the local desktop and immediately releases all
    /// held remote mouse/keyboard inputs.
    pub(crate) fn begin_slide_out(&mut self, now: Instant) -> Vec<UiCommand> {
        let mut cmds = self.viewer.release_all_control_now();
        if self.audio_follow_active
            && self.presentation == SlidePresentation::FullDisplay
            && !self.viewer.audio_muted
        {
            self.viewer.audio_muted = true;
            if let Some(session_id) = self.viewer.active_stream_session_id {
                cmds.push(UiCommand::SetUspAudioMuted {
                    session_id: Some(session_id),
                    muted: true,
                });
            }
        }
        self.audio_follow_active = false;
        self.demoting_to_physical = false;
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
        self.pending_edge_push = None;
        self.pending_edge_kind = None;
        self.pending_edge_cursor_frac = 0.5;
        self.pending_edge_progress = 0.0;
        self.drawer_leave_since = None;
        if self.phase != SlidePhase::Hidden {
            self.phase = SlidePhase::SlidingOut;
            self.last_frame_at = now;
        }
        cmds
    }

    /// Starts the 190 ms slide-out animation for lossless `"放回原屏"` demotion WITHOUT calling
    /// `release_all_control_now()` (which would emit `SetRemoteWindowControl { target: None }` /
    /// `FocusLeave`), preserving the remote physical control lease intact while `DeskEngine`
    /// atomically releases held inputs and hands control back to the physical display.
    pub(crate) fn begin_slide_out_for_demote(&mut self, now: Instant) -> Vec<UiCommand> {
        self.viewer
            .clear_local_control_tracking_without_focus_leave();
        let mut cmds = Vec::new();
        if self.audio_follow_active
            && self.presentation == SlidePresentation::FullDisplay
            && !self.viewer.audio_muted
        {
            self.viewer.audio_muted = true;
            if let Some(session_id) = self.viewer.active_stream_session_id {
                cmds.push(UiCommand::SetUspAudioMuted {
                    session_id: Some(session_id),
                    muted: true,
                });
            }
        }
        self.audio_follow_active = false;
        self.demoting_to_physical = true;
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
        self.pending_edge_push = None;
        self.pending_edge_kind = None;
        self.pending_edge_cursor_frac = 0.5;
        self.pending_edge_progress = 0.0;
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
        self.viewer.hide_mac_video_layer();
        self.phone_pinned = false;
        self.drawer_opened_at = None;
        self.drawer_pointer_seen = false;
        self.drawer_leave_since = None;
        self.anim_t = 0.0;
        self.local_snapshot = None;
        self.hud_revealed = false;
        self.hud_reveal_t = 0.0;
        self.hud_hide_at = None;
        self.last_hud_capsule_rect = None;
        self.popover_open = false;
        self.ime_open = false;
        self.hotkeys_open = false;
        self.esc_last_pressed_at = None;
        self.return_edge_armed = false;
        self.return_edge_dwell_since = None;
        self.pending_edge_push = None;
        self.pending_edge_kind = None;
        self.pending_edge_cursor_frac = 0.5;
        self.pending_edge_progress = 0.0;
        self.entered_at = None;
        self.monitor_switched_at = None;
        self.has_chained_parent = false;
        self.chained_parents.clear();
        self.return_edge_occupied = false;
        self.placed = false;
        self.reset_mac_elevation();
        self.audio_follow_active = false;
        self.demoting_to_physical = false;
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
        self.viewer.hide_mac_video_layer();
        self.phone_pinned = false;
        self.drawer_opened_at = None;
        self.drawer_pointer_seen = false;
        self.drawer_leave_since = None;
        self.anim_t = 0.0;
        self.local_snapshot = None;
        self.hud_revealed = false;
        self.hud_reveal_t = 0.0;
        self.hud_hide_at = None;
        self.last_hud_capsule_rect = None;
        self.popover_open = false;
        self.ime_open = false;
        self.hotkeys_open = false;
        self.esc_last_pressed_at = None;
        self.return_edge_armed = false;
        self.return_edge_dwell_since = None;
        self.pending_edge_push = None;
        self.pending_edge_kind = None;
        self.pending_edge_cursor_frac = 0.5;
        self.pending_edge_progress = 0.0;
        self.entered_at = None;
        self.monitor_switched_at = None;
        self.has_chained_parent = false;
        self.chained_parents.clear();
        self.return_edge_occupied = false;
        self.placed = false;
        self.reset_mac_elevation();
        self.demoting_to_physical = false;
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
        self.viewer.hide_mac_video_layer();
        self.phone_pinned = false;
        self.drawer_opened_at = None;
        self.drawer_pointer_seen = false;
        self.drawer_leave_since = None;
        self.anim_t = 0.0;
        self.local_snapshot = None;
        self.hud_revealed = false;
        self.hud_reveal_t = 0.0;
        self.hud_hide_at = None;
        self.last_hud_capsule_rect = None;
        self.popover_open = false;
        self.ime_open = false;
        self.hotkeys_open = false;
        self.esc_last_pressed_at = None;
        self.return_edge_armed = false;
        self.return_edge_dwell_since = None;
        self.pending_edge_push = None;
        self.pending_edge_kind = None;
        self.pending_edge_cursor_frac = 0.5;
        self.pending_edge_progress = 0.0;
        self.entered_at = None;
        self.monitor_switched_at = None;
        self.has_chained_parent = false;
        self.chained_parents.clear();
        self.return_edge_occupied = false;
        self.placed = false;
        self.reset_mac_elevation();
        self.audio_follow_active = false;
        self.demoting_to_physical = false;
        cmds
    }

    // Forwarding helpers so `main.rs` can route USP push events identically to `RemoteViewerState`.

    pub(crate) fn matches_active_usp_frame(&self, frame: &UspUiFrame) -> bool {
        self.viewer.matches_active_usp_frame(frame)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn on_usp_started(
        &mut self,
        request_id: u64,
        session_id: u64,
        target: &UiTarget,
        mode: unbezel_runtime::UspStreamMode,
    ) {
        self.on_usp_started_with_dims(request_id, session_id, target, 0, 0, mode);
    }

    pub(crate) fn on_usp_started_with_dims(
        &mut self,
        request_id: u64,
        session_id: u64,
        target: &UiTarget,
        width: u32,
        height: u32,
        mode: unbezel_runtime::UspStreamMode,
    ) {
        self.viewer
            .on_usp_started_with_dims(request_id, session_id, target, width, height, mode);
    }

    /// Computes the exact pre-first-frame `CpuScaled` receiver presentation for a full-display
    /// slide viewport once `UspStreamStarted` announces the negotiated `(width, height)`, so
    /// pre-warmed streams on non-native-GPU platforms (Windows/Linux) scale even frame 0 to the
    /// exact steady-state physical target size without an unscaled 16.9 MB frame-0 stall or 1px
    /// pool/scaler teardown bounce.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(crate) fn compute_pre_first_frame_cpu_presentation(
        &self,
        stream_w: u32,
        stream_h: u32,
        scale_factor: f32,
    ) -> Option<unbezel_runtime::UspViewerPresentation> {
        if self.presentation != SlidePresentation::FullDisplay
            || stream_w == 0
            || stream_h == 0
            || self.monitor_bounds.w < 120.0
            || self.monitor_bounds.h < 80.0
        {
            return None;
        }
        let stage_w = self.monitor_bounds.w;
        let stage_h = self.monitor_bounds.h;
        let (dw, dh) = if crate::remote_viewer::is_portrait_frame_on_landscape_host(
            stream_w, stream_h, stage_w, stage_h,
        ) {
            crate::remote_viewer::compute_portrait_card_size(
                stream_w,
                stream_h,
                stage_w,
                stage_h,
                scale_factor,
            )
        } else {
            crate::remote_viewer::compute_fitted_surface_size(
                stream_w,
                stream_h,
                stage_w,
                stage_h,
                scale_factor,
            )
        };
        crate::remote_viewer::compute_viewer_target_physical_size(dw, dh, None, scale_factor).map(
            |(width, height)| unbezel_runtime::UspViewerPresentation::CpuScaled { width, height },
        )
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
        let is_prewarm_skipped_asleep = !is_error
            && reason.as_deref() == Some(unbezel_runtime::hub::USP_PREWARM_SKIPPED_DISPLAY_ASLEEP);
        let matched = self
            .viewer
            .on_usp_stopped(request_id, session_id, target, reason, is_error);
        if matched
            && is_prewarm_skipped_asleep
            && matches!(self.phase, SlidePhase::SlidingIn | SlidePhase::Active)
        {
            self.attach_hub_prewarm_request(false, false);
        }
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
            self.last_hud_capsule_rect = None;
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
                self.last_hud_capsule_rect = None;
            } else {
                return Some(hide_at.saturating_duration_since(now));
            }
        }
        None
    }

    /// Evaluates full-display edge crossings while `SlidePhase::Active`:
    /// 1. **Internal remote multi-monitor seams**: if the controlled peer reports `>= 2` monitors
    ///    and `push_edge` touches another monitor on the same host (per Windows/macOS arrangement),
    ///    switches `display_index` seamlessly after a snappy `75 ms` dwell (with `320 ms` post-switch
    ///    anti-bounce).
    /// 2. **Outer boundaries** (no sibling monitor on `push_edge`): either steps back along the
    ///    slide stack (`return_edge`) or chains forward into an adjacent connected `SlideScreen` peer,
    ///    guarded by:
    ///    - `750 ms` post-entry settle grace (prevents unconscious reverse bounce-back after crossing)
    ///    - `80 px` inward arming distance from `entry_edge`
    ///    - `56 px` corner dead-zone (protects top-right `X` close buttons & taskbar corners)
    ///    - `220 ms` deliberate edge dwell (with live `pending_edge_progress` cobalt glow)
    ///    - suppressed while dragging, holding relative lock, or interacting with HUD/IME overlays.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn update_slide_edge_crossing(
        &mut self,
        now: Instant,
        pointer: Option<(f32, f32)>,
        win_w: f32,
        win_h: f32,
        snap: &AppSnapshot,
    ) -> (Option<SlideEdgeAction>, Option<Duration>) {
        if self.phase != SlidePhase::Active
            || self.viewer.relative_pointer_lock
            || self.viewer.ime_open
            || self.viewer.drag_left_down
            || self.viewer.drag_middle_down
            || self.popover_open
            || self.hotkeys_open
            || win_w < 64.0
            || win_h < 64.0
        {
            self.pending_edge_push = None;
            self.pending_edge_kind = None;
            self.pending_edge_progress = 0.0;
            self.return_edge_dwell_since = None;
            return (None, None);
        }
        let Some((px, py)) = pointer else {
            self.pending_edge_push = None;
            self.pending_edge_kind = None;
            self.pending_edge_progress = 0.0;
            self.return_edge_dwell_since = None;
            return (None, None);
        };

        let dist_from_entry = edge_distance(self.entry_edge, px, py, win_w, win_h);
        if !self.return_edge_armed {
            let arm_px = if self.monitor_switched_at.is_some() {
                INTERNAL_MONITOR_ARM_INWARD_PX
            } else {
                RETURN_EDGE_ARM_INWARD_PX
            };
            if dist_from_entry > arm_px {
                self.return_edge_armed = true;
            }
        }

        let Some((push_edge, cursor_frac)) = detect_viewport_edge_band(px, py, win_w, win_h) else {
            self.pending_edge_push = None;
            self.pending_edge_kind = None;
            self.pending_edge_progress = 0.0;
            self.return_edge_dwell_since = None;
            return (None, None);
        };

        // Priority 0: OS-internal local monitor seam ALWAYS takes priority so the cursor crosses
        // freely between adjacent local monitors without sticking or dismissing this viewport.
        if is_local_edge_internal(snap, self.monitor_index, push_edge, cursor_frac) {
            self.pending_edge_push = None;
            self.pending_edge_kind = None;
            self.pending_edge_progress = 0.0;
            self.return_edge_dwell_since = None;
            return (None, None);
        }

        let monitors = target_monitors_for(snap, self.target.as_ref());

        // Priority 1: Internal multi-monitor seam inside the controlled peer (respects OS layout).
        if monitors.len() >= 2
            && let Some((next_idx, mapped_frac)) = unbezel_runtime::find_adjacent_monitor(
                monitors,
                self.viewer.display_index as usize,
                push_edge,
                cursor_frac,
            )
        {
            if push_edge == self.entry_edge && !self.return_edge_armed {
                self.pending_edge_push = None;
                self.pending_edge_kind = None;
                self.pending_edge_progress = 0.0;
                return (None, None);
            }
            if let Some(ref_time) = self.monitor_switched_at.or(self.entered_at) {
                let since = now.saturating_duration_since(ref_time);
                if since < INTERNAL_MONITOR_SWITCH_GRACE {
                    self.pending_edge_push = None;
                    self.pending_edge_kind = None;
                    self.pending_edge_progress = 0.0;
                    return (None, Some(INTERNAL_MONITOR_SWITCH_GRACE.saturating_sub(since)));
                }
            }
            let started = match self.pending_edge_push {
                Some((e, at)) if e == push_edge => at,
                _ => {
                    self.pending_edge_push = Some((push_edge, now));
                    now
                }
            };
            self.pending_edge_kind = Some(PendingSlideEdgeKind::InternalMonitor);
            self.pending_edge_cursor_frac = cursor_frac;
            let elapsed = now.saturating_duration_since(started);
            self.pending_edge_progress =
                (elapsed.as_secs_f32() / INTERNAL_MONITOR_DWELL.as_secs_f32()).clamp(0.0, 1.0);
            if elapsed >= INTERNAL_MONITOR_DWELL {
                self.pending_edge_push = None;
                self.pending_edge_kind = None;
                self.pending_edge_progress = 0.0;
                self.return_edge_armed = false;
                return (
                    Some(SlideEdgeAction::SwitchMonitor {
                        next_index: next_idx as u32,
                        push_edge,
                        mapped_frac,
                    }),
                    None,
                );
            }
            return (None, Some(INTERNAL_MONITOR_DWELL.saturating_sub(elapsed)));
        }

        // Priority 2 / 3: Outer boundary of the remote peer on an OS outer edge.
        let effective_return_occupied = self.return_edge_occupied
            || is_local_return_edge_occupied(snap, self.monitor_index, self.return_edge);
        let (chained_parents, effective_has_parent) = self.effective_chained_parents(snap);
        let return_connected = self.active_peer_id().is_none_or(|peer_id| {
            let return_target_id = if effective_has_parent {
                chained_parents
                    .last()
                    .map_or_else(|| snap.local_id(), String::as_str)
            } else {
                snap.local_id()
            };
            can_monitor_return_to_target(
                snap,
                peer_id,
                self.viewer.display_index as usize,
                push_edge,
                return_target_id,
            )
        });
        let is_normal_return =
            push_edge == self.return_edge && !effective_return_occupied && return_connected;
        let can_chain = !is_normal_return
            && self.active_peer_id().is_some_and(|peer_id| {
                has_chained_slide_neighbor(
                    snap,
                    peer_id,
                    self.viewer.display_index as usize,
                    push_edge,
                    cursor_frac,
                    chained_parents,
                )
            });
        let edge_kind = if is_normal_return {
            PendingSlideEdgeKind::NormalReturn
        } else if can_chain {
            PendingSlideEdgeKind::ChainPeer
        } else {
            self.pending_edge_push = None;
            self.pending_edge_kind = None;
            self.pending_edge_progress = 0.0;
            self.return_edge_dwell_since = None;
            return (None, None);
        };

        // Corner guard protects window close buttons (top-right `X`) & taskbar corners.
        if is_in_outer_edge_corner_guard(push_edge, px, py, win_w, win_h) {
            self.pending_edge_push = None;
            self.pending_edge_kind = None;
            self.pending_edge_progress = 0.0;
            self.return_edge_dwell_since = None;
            return (None, None);
        }

        // Anti-bounce 1: must first move > 80 px inward from the edge we just arrived on.
        if push_edge == self.entry_edge && !self.return_edge_armed {
            self.pending_edge_push = None;
            self.pending_edge_kind = None;
            self.pending_edge_progress = 0.0;
            self.return_edge_dwell_since = None;
            return (None, None);
        }

        // Anti-bounce 2: post-entry settle grace (750 ms) stops immediate reverse disorientation bounce.
        if let Some(entered_at) = self.entered_at {
            let since_enter = now.saturating_duration_since(entered_at);
            if since_enter < POST_ENTRY_OUTER_EDGE_GRACE {
                self.pending_edge_push = None;
                self.pending_edge_kind = None;
                self.pending_edge_progress = 0.0;
                self.return_edge_dwell_since = None;
                return (
                    None,
                    Some(POST_ENTRY_OUTER_EDGE_GRACE.saturating_sub(since_enter)),
                );
            }
        }

        let started = match self.pending_edge_push {
            Some((e, at)) if e == push_edge => at,
            _ => {
                self.pending_edge_push = Some((push_edge, now));
                self.return_edge_dwell_since = Some(now);
                now
            }
        };
        self.pending_edge_kind = Some(edge_kind);
        self.pending_edge_cursor_frac = cursor_frac;
        let elapsed = now.saturating_duration_since(started);
        self.pending_edge_progress =
            (elapsed.as_secs_f32() / RETURN_EDGE_DWELL.as_secs_f32()).clamp(0.0, 1.0);
        if elapsed >= RETURN_EDGE_DWELL {
            self.pending_edge_push = None;
            self.pending_edge_kind = None;
            self.pending_edge_progress = 0.0;
            self.return_edge_dwell_since = None;
            self.return_edge_armed = false;
            (
                Some(SlideEdgeAction::CrossOuterEdge {
                    push_edge,
                    cursor_frac,
                    is_return: matches!(edge_kind, PendingSlideEdgeKind::NormalReturn),
                }),
                None,
            )
        } else {
            (None, Some(RETURN_EDGE_DWELL.saturating_sub(elapsed)))
        }
    }

    /// Backwards-compatible wrapper used by focused return-edge unit tests.
    #[cfg(test)]
    pub(crate) fn update_return_edge_dwell(
        &mut self,
        now: Instant,
        pointer: Option<(f32, f32)>,
        win_w: f32,
        win_h: f32,
    ) -> (bool, Option<Duration>) {
        let empty = AppSnapshot::default();
        let (action, delay) = self.update_slide_edge_crossing(now, pointer, win_w, win_h, &empty);
        let triggered = matches!(
            action,
            Some(SlideEdgeAction::CrossOuterEdge {
                is_return: true,
                ..
            })
        );
        (triggered, delay)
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

fn edge_distance(edge: Edge, px: f32, py: f32, win_w: f32, win_h: f32) -> f32 {
    match edge {
        Edge::Left => px.max(0.0),
        Edge::Right => (win_w - 1.0 - px).max(0.0),
        Edge::Top => py.max(0.0),
        Edge::Bottom => (win_h - 1.0 - py).max(0.0),
    }
}

fn detect_viewport_edge_band(px: f32, py: f32, win_w: f32, win_h: f32) -> Option<(Edge, f32)> {
    let candidates = [
        (Edge::Left, edge_distance(Edge::Left, px, py, win_w, win_h)),
        (Edge::Right, edge_distance(Edge::Right, px, py, win_w, win_h)),
        (Edge::Top, edge_distance(Edge::Top, px, py, win_w, win_h)),
        (
            Edge::Bottom,
            edge_distance(Edge::Bottom, px, py, win_w, win_h),
        ),
    ];
    let (edge, dist) = candidates
        .into_iter()
        .min_by(|a, b| a.1.total_cmp(&b.1))?;
    if dist > RETURN_EDGE_BAND_PX {
        return None;
    }
    let frac = if edge.is_horizontal_crossing() {
        (py / (win_h - 1.0).max(1.0)).clamp(0.0, 1.0)
    } else {
        (px / (win_w - 1.0).max(1.0)).clamp(0.0, 1.0)
    };
    Some((edge, frac))
}

fn is_in_outer_edge_corner_guard(edge: Edge, px: f32, py: f32, win_w: f32, win_h: f32) -> bool {
    let (pos, span) = if edge.is_horizontal_crossing() {
        (py, win_h)
    } else {
        (px, win_w)
    };
    if span < 300.0 {
        return false;
    }
    let guard = OUTER_EDGE_CORNER_GUARD_PX.min(span * 0.14);
    pos < guard || pos > span - guard
}

fn build_slide_space_layout(snap: &AppSnapshot) -> unbezel_runtime::SpaceLayout {
    let mut layout = unbezel_runtime::SpaceLayout::new();
    if let Some(ref local) = snap.local_device {
        let placed = unbezel_runtime::PlacedDevice::new(local.clone(), 0.0, 0.0);
        let _ = layout.upsert_device(placed);
        if !snap.local_monitors.is_empty() {
            let _ = layout.update_desktop(&local.id, local.display, snap.local_monitors.clone());
        }
    }
    for peer in &snap.connected_peers {
        let placed = unbezel_runtime::PlacedDevice::new(
            peer.device.clone(),
            peer.origin_x_mm,
            peer.origin_y_mm,
        );
        let _ = layout.upsert_device(placed);
        if !peer.monitors.is_empty() {
            let _ = layout.update_desktop(
                &peer.device.id,
                peer.device.display,
                peer.monitors.clone(),
            );
        }
        layout.set_screen_asleep(
            &peer.device.id,
            peer.screen_off || (!peer.connected && !peer.reachable),
        );
    }
    layout
}

/// Checks whether pushing `push_edge` from `active_peer_id`'s monitor `display_index` physically
/// connects to `return_target_id` in the 2D Desk Space topology, matching
/// `DeskEngine::handle_slide_cross_outer_edge` in `unbezel-core`.
fn can_monitor_return_to_target(
    snap: &AppSnapshot,
    active_peer_id: &str,
    display_index: usize,
    push_edge: Edge,
    return_target_id: &str,
) -> bool {
    if snap.local_device.is_none() || return_target_id.is_empty() {
        return true;
    }
    let layout = build_slide_space_layout(snap);
    layout.monitor_edge_connects_to_target(
        &unbezel_proto::DeviceId::new(active_peer_id),
        display_index,
        push_edge,
        &unbezel_proto::DeviceId::new(return_target_id),
    )
}

/// Checks whether the active `SlideScreen` peer (`active_peer_id`) has another eligible
/// `SlideScreen` peer touching `push_edge` in the 2D millimeter Desk Space topology (including
/// bridge-collapse across offline/asleep intermediates and slide-edge fallback), matching
/// `DeskEngine::resolve_chained_slide_neighbor` in `unbezel-core`.
fn has_chained_slide_neighbor(
    snap: &AppSnapshot,
    active_peer_id: &str,
    display_index: usize,
    push_edge: Edge,
    cursor_frac: f32,
    chained_parents: &[String],
) -> bool {
    let Some(cur) = snap
        .connected_peers
        .iter()
        .find(|p| (p.connected || p.reachable) && p.device.id.as_str() == active_peer_id)
    else {
        return false;
    };
    let layout = build_slide_space_layout(snap);
    let frac = if cursor_frac.is_finite() {
        cursor_frac.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let (px, py) = unbezel_runtime::monitor_edge_to_desktop_px(
        &cur.monitors,
        cur.device.display,
        display_index,
        push_edge,
        frac,
    );
    let from_id = cur.device.id.clone();
    let local_id = snap.local_id();
    let eligible = |cand_id: &unbezel_proto::DeviceId| {
        let cid = cand_id.as_str();
        if cid == active_peer_id
            || cid == local_id
            || chained_parents.iter().any(|p| p == cid)
            || !layout.monitor_edge_connects_for_chain(&from_id, display_index, push_edge, cand_id)
        {
            return false;
        }
        snap.connected_peers.iter().any(|cand| {
            (cand.connected || cand.reachable)
                && !cand.screen_off
                && cand.device.id.as_str() == cid
                && cand.device.role.accepts_edge_crossing()
                && snap.is_slide_screen(cid)
        })
    };
    layout
        .resolve_slide_edge_crossing(&from_id, push_edge, px, py, false, true, eligible)
        .is_some()
}

/// Resolves the edge-crossing pointer in monitor-local coordinates `(px, py)` together with
/// effective monitor span `(edge_w, edge_h)` for a `FullDisplay` `SlideViewport`.
///
/// Defense-in-depth against OS system surfaces (such as the macOS Dock at the bottom edge or
/// Menu Bar at the top edge) that can steal `mouseMoved` hover (`ui_pointer == None`) or
/// constrain the window frame inside `visibleFrame`:
/// - When `global_pointer` is available and falls inside `monitor_bounds` (with a 2 px edge
///   tolerance), uses `(gx - mon.x, gy - mon.y)` whenever `ui_pointer` is `None` OR the global
///   cursor is closer to a physical monitor edge than the window-local cursor.
/// - Never fires when `global_pointer` belongs to a different local monitor.
pub(crate) fn resolve_full_display_edge_pointer(
    ui_pointer: Option<(f32, f32)>,
    global_pointer: Option<(f32, f32)>,
    win_origin: Option<(f32, f32)>,
    win_w: f32,
    win_h: f32,
    monitor_bounds: Rect,
) -> (Option<(f32, f32)>, f32, f32) {
    let use_monitor_span = monitor_bounds.w >= 320.0 && monitor_bounds.h >= 240.0;
    let (edge_w, edge_h) = if use_monitor_span {
        (monitor_bounds.w, monitor_bounds.h)
    } else {
        (win_w, win_h)
    };

    let global_local = if use_monitor_span {
        global_pointer.and_then(|(gx, gy)| {
            let tol = 2.0;
            if gx >= monitor_bounds.x - tol
                && gx <= monitor_bounds.x + monitor_bounds.w + tol
                && gy >= monitor_bounds.y - tol
                && gy <= monitor_bounds.y + monitor_bounds.h + tol
            {
                let lx = (gx - monitor_bounds.x).clamp(0.0, (monitor_bounds.w - 1.0).max(0.0));
                let ly = (gy - monitor_bounds.y).clamp(0.0, (monitor_bounds.h - 1.0).max(0.0));
                Some((lx, ly))
            } else {
                None
            }
        })
    } else {
        None
    };

    let ui_local = ui_pointer.map(|(px, py)| {
        if use_monitor_span && let Some((wx, wy)) = win_origin {
            (
                (wx - monitor_bounds.x + px).clamp(0.0, (monitor_bounds.w - 1.0).max(0.0)),
                (wy - monitor_bounds.y + py).clamp(0.0, (monitor_bounds.h - 1.0).max(0.0)),
            )
        } else {
            (px, py)
        }
    });

    let chosen = match (ui_local, global_local) {
        (None, Some(gl)) => Some(gl),
        (Some(ul), Some(gl)) => {
            // If OS global pointer is right on a physical monitor edge (e.g. cursor moved down
            // into a visible macOS Dock strip below a constrained window), trust the OS pointer.
            let gl_at_edge = detect_viewport_edge_band(gl.0, gl.1, edge_w, edge_h).is_some();
            if gl_at_edge { Some(gl) } else { Some(ul) }
        }
        (Some(ul), None) => Some(ul),
        (None, None) => None,
    };

    (chosen, edge_w, edge_h)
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
    let reveal_t = ease_out_cubic(state.hud_reveal_t);
    if reveal_t <= 0.01 && !state.hud_revealed {
        if state.phase == SlidePhase::Active {
            // Quiet 48×4 whisper handle at top-center so users always know where to reveal the HUD.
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
    let mut demote_clicked = false;
    let can_demote = state
        .active_peer_id()
        .is_some_and(|pid| snap.can_demote_to_physical(pid));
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

                        // 放回原屏 (lossless demotion back to physical edge-crossing while keeping focus)
                        if can_demote
                            && ui
                                .button("放回原屏")
                                .outline()
                                .small()
                                .tooltip("退出本地画面，保持远端实体跨屏键鼠控制")
                                .clicked()
                        {
                            demote_clicked = true;
                        }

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

    if demote_clicked {
        let now = Instant::now();
        if let Some(peer_id) = state.active_peer_id().map(str::to_owned) {
            commands.extend(state.begin_slide_out_for_demote(now));
            commands.push(UiCommand::DemoteTargetToPhysical { device_id: peer_id });
            actions.demote_to_physical = true;
        }
    } else if handoff_clicked {
        actions.handoff_to_window = true;
    } else if return_clicked {
        commands.extend(state.begin_slide_out(Instant::now()));
        commands.push(UiCommand::ExitSlideMonitor {
            monitor_index: state.monitor_index,
        });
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
    allow_kb_sync: bool,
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

    // Local double-Esc quick collapse when IME pill isn't consuming Esc (including transitions).
    if matches!(state.phase, SlidePhase::Active | SlidePhase::SlidingIn)
        && !state.viewer.ime_open
        && ui.key_pressed(Key::Escape)
    {
        let is_double = state
            .esc_last_pressed_at
            .is_some_and(|prev| now.saturating_duration_since(prev) <= DOUBLE_ESC_WINDOW);
        if is_double {
            state.viewer.transition_phase = RemoteTransitionPhase::None;
            commands.extend(state.begin_slide_out(now));
            commands.push(UiCommand::ExitSlideMonitor {
                monitor_index: state.monitor_index,
            });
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
        commands.push(UiCommand::ExitSlideMonitor {
            monitor_index: state.monitor_index,
        });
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
        state.viewer.hide_mac_video_layer();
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
                                Rect {
                                    x: 0.0,
                                    y: 0.0,
                                    w: stage_w,
                                    h: stage_h,
                                },
                                stage_w,
                                stage_h,
                                2.0,
                                false,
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

    if state.viewer.pending_return_to_local {
        state.viewer.pending_return_to_local = false;
        state.viewer.transition_phase = RemoteTransitionPhase::None;
        collapse_clicked = true;
    }
    if state.viewer.pending_retry_connect {
        state.viewer.pending_retry_connect = false;
        actions.retry_connect = true;
    }

    if handoff_clicked {
        actions.handoff_to_window = true;
    } else if collapse_clicked {
        commands.extend(state.begin_slide_out(now));
        commands.push(UiCommand::ExitSlideMonitor {
            monitor_index: state.monitor_index,
        });
        actions.return_to_local = true;
    }

    if state.phase == SlidePhase::Active {
        if allow_kb_sync {
            sync_remote_window_keyboard_passthrough(ui, &mut state.viewer, commands);
        } else {
            clear_unfocused_remote_window_passthrough(&mut state.viewer, commands);
        }
    }
}

/// Renders the borderless Slide-In Viewport window (`FullDisplay` or `PhoneDrawer`).
#[cfg(test)]
pub(crate) fn render_slide_viewport_window(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    state: &mut SlideViewportState,
    commands: &mut Vec<UiCommand>,
) -> SlideViewportActions {
    render_slide_viewport_window_with_focus(ui, snap, state, true, commands)
}

/// Renders the borderless Slide-In Viewport window while cooperating with sibling monitor
/// viewports on single-owner keyboard passthrough (`allow_kb_sync`).
#[allow(clippy::too_many_lines)]
pub(crate) fn render_slide_viewport_window_with_focus(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    state: &mut SlideViewportState,
    allow_kb_sync: bool,
    commands: &mut Vec<UiCommand>,
) -> SlideViewportActions {
    let mut actions = SlideViewportActions::default();
    let now = Instant::now();

    if state.phase == SlidePhase::Hidden {
        state.viewer.hide_mac_video_layer();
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
    let target_connected = match state.viewer.target.as_ref() {
        Some(UiTarget::Peer(id)) => snap.peer_by_id(id).is_none_or(|p| p.connected),
        _ => true,
    };
    if state.viewer.auto_stream_pending
        && state.phase == SlidePhase::Active
        && state.viewer.is_remote_target()
        && target_connected
        && !state.viewer.transition_phase.is_in_progress()
        && !state.viewer.transition_phase.is_failed()
        && !state.viewer.is_usp_active()
        && state.viewer.last_error.is_none()
        && let Some(cmd) = state.viewer.start_stream()
    {
        commands.push(cmd);
    }

    if state.presentation == SlidePresentation::PhoneDrawer {
        render_phone_drawer_viewport(ui, snap, state, now, allow_kb_sync, commands, &mut actions);
        return actions;
    }

    if state.phase == SlidePhase::Active {
        sync_remembered_adaptive_display_profile(
            ui,
            snap,
            &mut state.viewer,
            Some(state.monitor_index),
            commands,
        );
    }

    // Place window cleanly onto the true signed logical OS monitor bounds on first frame or
    // monitor topology change (matching control_banner.rs / table_drawer.rs).
    let os_monitors: Vec<Rect> = ui.monitors().iter().map(|m| m.bounds).collect();
    let resolved_bounds =
        resolve_logical_monitor_bounds(&os_monitors, state.monitor_index, state.monitor_bounds);
    let bounds_changed = !os_monitors.is_empty() && resolved_bounds != state.monitor_bounds;
    if !state.placed || bounds_changed {
        state.monitor_bounds = resolved_bounds;
        if resolved_bounds.w >= 320.0 && resolved_bounds.h >= 240.0 {
            ui.set_window_size(resolved_bounds.w, resolved_bounds.h);
            ui.set_window_position(resolved_bounds.x, resolved_bounds.y);
        }
        state.placed = true;
        state.reset_mac_elevation();
    }
    #[cfg(all(target_os = "macos", not(test)))]
    if !state.mac_elevated
        && state.monitor_bounds.w >= 320.0
        && state.monitor_bounds.h >= 240.0
    {
        if state.should_attempt_mac_elevation(now) {
            let title = slide_viewport_window_title(state.monitor_index, state.presentation);
            let ok = unbezel_platform::mac::elevate_window_above_dock(
                &title,
                (
                    state.monitor_bounds.x,
                    state.monitor_bounds.y,
                    state.monitor_bounds.w,
                    state.monitor_bounds.h,
                ),
            );
            state.record_mac_elevation_result(ok, now);
        }
        if let Some(delay) = state.mac_elevation_retry_delay(now) {
            ui.request_repaint_after(delay);
        }
    }

    // Local double-Esc quick return when IME pill isn't consuming Esc (including connecting/waking).
    // Scoped strictly to this monitor (`ExitSlideMonitor`) so sibling monitor viewports remain intact.
    if matches!(state.phase, SlidePhase::Active | SlidePhase::SlidingIn)
        && !state.viewer.ime_open
        && ui.key_pressed(Key::Escape)
    {
        let is_double = state
            .esc_last_pressed_at
            .is_some_and(|prev| now.saturating_duration_since(prev) <= DOUBLE_ESC_WINDOW);
        if is_double {
            state.viewer.transition_phase = RemoteTransitionPhase::None;
            commands.extend(state.begin_slide_out(now));
            commands.push(UiCommand::ExitSlideMonitor {
                monitor_index: state.monitor_index,
            });
            actions.return_to_local = true;
        } else {
            state.esc_last_pressed_at = Some(now);
        }
    }

    let (win_w, win_h) = ui.window_size();
    let pointer = ui.pointer();
    #[cfg(not(test))]
    let global_pointer = phone_drawer_global_pointer(ui);
    #[cfg(test)]
    let global_pointer: Option<(f32, f32)> = None;
    let (edge_pointer, edge_w, edge_h) = resolve_full_display_edge_pointer(
        pointer,
        global_pointer,
        ui.window_position(),
        win_w,
        win_h,
        state.monitor_bounds,
    );
    let (edge_action, edge_dwell_delay) =
        state.update_slide_edge_crossing(now, edge_pointer, edge_w, edge_h, snap);
    match edge_action {
        Some(SlideEdgeAction::SwitchMonitor {
            next_index,
            push_edge,
            mapped_frac,
        }) => {
            if let Some(ref outgoing) = state.viewer.last_frame {
                state.local_snapshot = outgoing
                    .bitmap_if_ready()
                    .cloned()
                    .or_else(|| state.viewer.last_cpu_bitmap.clone());
            }
            state.viewer.display_index = next_index;
            state.edge = push_edge;
            state.entry_edge = push_edge.opposite();
            state.return_edge_armed = false;
            state.monitor_switched_at = Some(now);
            state.anim_t = 0.0;
            state.last_frame_at = now;
            state.phase = SlidePhase::SlidingIn;
            if let Some(cmd) = state.viewer.start_stream() {
                commands.push(cmd);
            }
            commands.push(UiCommand::WarpLocalSlideMonitorCursor {
                monitor_index: state.monitor_index,
                entry_edge: push_edge.opposite(),
                cursor_frac: mapped_frac,
            });
            // Immediately warp the remote Windows/macOS cursor onto the newly selected monitor
            // along its aligned entry seam so cursor motion stays 100% continuous.
            if let Some(ref target) = state.target {
                let monitors = target_monitors_for(snap, Some(target));
                if let Some(m) = monitors.get(next_index as usize) {
                    let inset = 16.0_f32.min(m.width as f32 * 0.25).min(m.height as f32 * 0.25);
                    let max_x = (m.x + m.width).saturating_sub(1) as f32;
                    let max_y = (m.y + m.height).saturating_sub(1) as f32;
                    let rx = match push_edge.opposite() {
                        Edge::Left => (m.x as f32 + inset).min(max_x),
                        Edge::Right => (max_x - inset).max(m.x as f32),
                        Edge::Top | Edge::Bottom => {
                            (m.x as f32 + mapped_frac * m.width.saturating_sub(1) as f32)
                                .clamp(m.x as f32, max_x)
                        }
                    };
                    let ry = match push_edge.opposite() {
                        Edge::Top => (m.y as f32 + inset).min(max_y),
                        Edge::Bottom => (max_y - inset).max(m.y as f32),
                        Edge::Left | Edge::Right => {
                            (m.y as f32 + mapped_frac * m.height.saturating_sub(1) as f32)
                                .clamp(m.y as f32, max_y)
                        }
                    };
                    commands.push(UiCommand::RemotePointerMove {
                        target: target.clone(),
                        x_px: rx,
                        y_px: ry,
                    });
                }
            }
            ui.request_repaint();
        }
        Some(SlideEdgeAction::CrossOuterEdge {
            push_edge,
            cursor_frac,
            is_return,
        }) => {
            let (_, effective_has_parent) = state.effective_chained_parents(snap);
            if is_return && !effective_has_parent {
                state.edge = state.return_edge.opposite();
                commands.extend(state.begin_slide_out(now));
            } else if let Some(ref outgoing) = state.viewer.last_frame {
                state.local_snapshot = outgoing
                    .bitmap_if_ready()
                    .cloned()
                    .or_else(|| state.viewer.last_cpu_bitmap.clone());
            }
            commands.push(UiCommand::SlideCrossOuterEdge {
                monitor_index: state.monitor_index,
                edge: push_edge,
                display_index: state.viewer.display_index,
                cursor_frac,
            });
            ui.request_repaint();
        }
        None => {
            if let Some(delay) = edge_dwell_delay {
                ui.request_repaint_after(delay);
            } else {
                #[cfg(not(test))]
                if state.phase == SlidePhase::Active
                    && let Some(poll_interval) =
                        idle_edge_poll_interval(pointer, global_pointer, state.monitor_bounds)
                {
                    // Poll OS global pointer when window MouseMoved is paused (e.g. macOS Dock /
                    // Menu Bar at 32 ms), backing off to 150 ms while the pointer is on another monitor.
                    ui.request_repaint_after(poll_interval);
                }
            }
        }
    }
    if let Some(delay) = state.update_hud_reveal(now, pointer, win_w) {
        ui.request_repaint_after(delay);
    }
    if state.advance_animation(now) {
        ui.request_repaint();
    }
    if state.phase == SlidePhase::Hidden {
        state.viewer.hide_mac_video_layer();
        actions.close_viewport = true;
        return actions;
    }

    let file_hover_remote = handle_remote_file_drop(ui, snap, &mut state.viewer, now, commands);
    let layout = compute_slide_pane_layout(state.edge, win_w, win_h, state.anim_t);
    let is_animating = layout.eased < 0.999;

    let uipi_banner_visible = state.viewer.peer_uipi_warning.as_ref().is_some_and(|(pid, _, _)| {
        state
            .viewer
            .peer_uipi_dismissed
            .as_ref()
            .is_none_or(|(did, _)| did != pid)
    });
    let overlays_blocking = state.popover_open
        || state.hotkeys_open
        || (state.hud_revealed
            && pointer_hits_hud_capsule(pointer, state.last_hud_capsule_rect, win_w))
        || (uipi_banner_visible && pointer_in_hud_hotzone(pointer, win_w, true))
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
                    rr,
                    rr.w,
                    rr.h,
                    0.0,
                    true,
                    !is_animating,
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

                    let hud_rect =
                        render_slide_hud_capsule(ui, snap, state, rr.w, commands, &mut actions);
                    state.last_hud_capsule_rect = hud_rect;
                    if let Some(hud_rect) = hud_rect {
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
            } else if !is_animating
                && state.pending_edge_progress > 0.05
                && let Some((push_edge, _)) = state.pending_edge_push
            {
                let progress = state.pending_edge_progress;
                let bar = Rect::new(0.0, 0.0, win_w, win_h);
                let strip = compute_edge_glow_window_bounds(push_edge, bar);
                ui.container(
                    Style::column()
                        .absolute()
                        .left(strip.x)
                        .top(strip.y)
                        .w(strip.w)
                        .h(strip.h),
                )
                .children(|ui| {
                    ui.canvas(strip.w, strip.h).paint(move |p| {
                        paint_edge_glow(p, push_edge, progress);
                    });
                });
            }
        });

    if state.viewer.pending_return_to_local {
        state.viewer.pending_return_to_local = false;
        state.viewer.transition_phase = RemoteTransitionPhase::None;
        commands.extend(state.begin_slide_out(now));
        commands.push(UiCommand::ExitSlideMonitor {
            monitor_index: state.monitor_index,
        });
        actions.return_to_local = true;
    }
    if state.viewer.pending_retry_connect {
        state.viewer.pending_retry_connect = false;
        actions.retry_connect = true;
    }

    if state.phase == SlidePhase::Active {
        if allow_kb_sync {
            sync_remote_window_keyboard_passthrough(ui, &mut state.viewer, commands);
        } else {
            clear_unfocused_remote_window_passthrough(&mut state.viewer, commands);
        }
    }

    actions
}

/// Formats the compact frosted target pill shown next to the edge-prewarm cobalt glow bar.
pub(crate) fn format_edge_target_pill(
    device_name: &str,
    needs_connect: bool,
    target_asleep: bool,
    file_drag: bool,
) -> String {
    let name = device_name.trim();
    if name.is_empty() {
        return String::new();
    }
    if file_drag {
        format!("→ {name} · 松手投放")
    } else if target_asleep {
        format!("→ {name} · 唤醒并进入")
    } else if needs_connect {
        format!("→ {name} · 按需接通")
    } else {
        format!("→ {name}")
    }
}

/// State for the subtle 4 px cobalt edge-preheat glow bar + frosted target pill while pushing
/// against a `SlideScreen` edge portal segment `[start_ratio..end_ratio]`.
#[derive(Debug, Clone)]
pub(crate) struct EdgeGlowState {
    pub(crate) device_id: String,
    pub(crate) device_name: String,
    pub(crate) edge: Edge,
    pub(crate) progress: f32,
    pub(crate) start_ratio: f32,
    pub(crate) end_ratio: f32,
    pub(crate) needs_connect: bool,
    pub(crate) target_asleep: bool,
    pub(crate) file_drag: bool,
    pub(crate) drag_dwell_since: Option<Instant>,
    pub(crate) drag_triggered: bool,
    pub(crate) monitor_bounds: Rect,
    pub(crate) monitor_index: usize,
    pub(crate) placed: bool,
}

impl Default for EdgeGlowState {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            device_name: String::new(),
            edge: Edge::Right,
            progress: 0.0,
            start_ratio: 0.0,
            end_ratio: 1.0,
            needs_connect: false,
            target_asleep: false,
            file_drag: false,
            drag_dwell_since: None,
            drag_triggered: false,
            monitor_bounds: Rect::new(0.0, 0.0, 1440.0, 900.0),
            monitor_index: 0,
            placed: false,
        }
    }
}

impl EdgeGlowState {
    pub(crate) fn has_target_label(&self) -> bool {
        !self.device_name.trim().is_empty()
    }

    pub(crate) fn target_pill_text(&self) -> String {
        format_edge_target_pill(
            &self.device_name,
            self.needs_connect,
            self.target_asleep,
            self.file_drag,
        )
    }

    /// Evaluates the ~180 ms dwell timer when dragging OS files onto a slide-in portal edge.
    /// Returns `(Some(UiCommand::TriggerDragEdgeSlide), None)` once armed and elapsed, or
    /// `(None, Some(remaining))` while still pre-warming.
    pub(crate) fn poll_file_drag_slide(
        &mut self,
        now: Instant,
    ) -> (Option<UiCommand>, Option<Duration>) {
        if !self.file_drag || self.progress <= 0.05 || self.device_id.is_empty() {
            self.drag_dwell_since = None;
            self.drag_triggered = false;
            return (None, None);
        }
        if self.drag_triggered {
            return (None, None);
        }
        let since = *self.drag_dwell_since.get_or_insert(now);
        let elapsed = now.saturating_duration_since(since);
        if elapsed >= DRAG_EDGE_SLIDE_DWELL {
            self.drag_triggered = true;
            (
                Some(UiCommand::TriggerDragEdgeSlide {
                    device_id: self.device_id.clone(),
                    edge: self.edge,
                }),
                None,
            )
        } else {
            (None, Some(DRAG_EDGE_SLIDE_DWELL.saturating_sub(elapsed)))
        }
    }
}

/// Renders the click-through 4 px cobalt edge-preheat glow bar scoped to `[start_ratio..end_ratio]`
/// plus the compact frosted target pill (`→ 设备名`).
#[allow(clippy::too_many_lines)]
pub(crate) fn render_edge_glow_window(
    ui: &mut Ui<'_>,
    state: &mut EdgeGlowState,
    close_glow: &mut bool,
    commands: &mut Vec<UiCommand>,
) {
    let progress = state.progress.clamp(0.0, 1.0);
    if progress <= 0.005 {
        state.placed = false;
        state.drag_dwell_since = None;
        state.drag_triggered = false;
        *close_glow = true;
        return;
    }

    let (drag_cmd, drag_wait) = state.poll_file_drag_slide(Instant::now());
    if let Some(cmd) = drag_cmd {
        commands.push(cmd);
    } else if let Some(wait) = drag_wait {
        ui.request_repaint_after(wait);
    }

    let has_label = state.has_target_label();
    let os_monitors: Vec<Rect> = ui.monitors().iter().map(|m| m.bounds).collect();
    let resolved_bounds =
        resolve_logical_monitor_bounds(&os_monitors, state.monitor_index, state.monitor_bounds);
    let bounds_diverged = !os_monitors.is_empty() && resolved_bounds != state.monitor_bounds;
    if !state.placed || bounds_diverged {
        if bounds_diverged {
            let prev = state.monitor_bounds;
            commands.push(UiCommand::RecordEdgeGlowEvent {
                reopen: false,
                detail: format!(
                    "edge_glow bounds_fix mon={} edge={:?} placed={} state_bounds=({:.0},{:.0},{:.0}x{:.0}) os_bounds=({:.0},{:.0},{:.0}x{:.0}) os_monitors={}",
                    state.monitor_index,
                    state.edge,
                    state.placed,
                    prev.x,
                    prev.y,
                    prev.w,
                    prev.h,
                    resolved_bounds.x,
                    resolved_bounds.y,
                    resolved_bounds.w,
                    resolved_bounds.h,
                    os_monitors.len(),
                ),
            });
        }
        state.monitor_bounds = resolved_bounds;
        let r = compute_edge_glow_portal_window_bounds(state.edge, resolved_bounds, has_label);
        ui.set_window_size(r.w, r.h);
        ui.set_window_position(r.x, r.y);
        state.placed = true;
    }

    let edge = state.edge;
    let start_ratio = state.start_ratio.clamp(0.0, 0.95);
    let end_ratio = state.end_ratio.clamp((start_ratio + 0.05).min(1.0), 1.0);
    let pill_text = state.target_pill_text();
    let (win_w, win_h) = ui.window_size();

    ui.stack().w(win_w).h(win_h).children(|ui| {
        ui.canvas(win_w, win_h).paint(move |p| {
            paint_edge_glow_scoped(p, edge, progress, start_ratio, end_ratio);
        });

        let has_pill_room = match edge {
            Edge::Left | Edge::Right => win_w >= 80.0,
            Edge::Top | Edge::Bottom => win_h >= 40.0,
        };
        if !pill_text.is_empty() && has_pill_room {
            let mid = f32::midpoint(start_ratio, end_ratio).clamp(0.08, 0.92);
            let pill_h = 28.0_f32;
            let pill_alpha = (0.35 + 0.65 * ease_out_cubic(progress)).clamp(0.0, 1.0);
            let accent_dot = if state.file_drag {
                Color::hex(0x284EF5)
            } else if state.target_asleep {
                Color::hex(0xD97706)
            } else {
                Color::hex(0x284EF5)
            };

            match edge {
                Edge::Left => {
                    let top = (win_h * mid - pill_h * 0.5).clamp(10.0, (win_h - pill_h - 10.0).max(10.0));
                    ui.row()
                        .absolute()
                        .left(12)
                        .top(top)
                        .h(pill_h)
                        .max_w((win_w - 20.0).max(60.0))
                        .px(10)
                        .gap(6)
                        .rounded(14)
                        .bg(Color::hex(0xFFFFFF).alpha(0.92 * pill_alpha))
                        .border(1, Color::hex(0xE5E9F0).alpha(pill_alpha))
                        .shadow(12, 3, a_card_shadow())
                        .items_center()
                        .children(|ui| {
                            ui.row()
                                .w(6)
                                .h(6)
                                .rounded(3)
                                .bg(accent_dot.alpha(pill_alpha))
                                .children(|_| {});
                            ui.text(&pill_text)
                                .text_sm()
                                .font_semibold()
                                .text_color(Color::hex(0x14161C).alpha(pill_alpha))
                                .truncate();
                        });
                }
                Edge::Right => {
                    let top = (win_h * mid - pill_h * 0.5).clamp(10.0, (win_h - pill_h - 10.0).max(10.0));
                    ui.row()
                        .absolute()
                        .left(8)
                        .top(top)
                        .w((win_w - 20.0).max(60.0))
                        .h(pill_h)
                        .justify_end()
                        .items_center()
                        .children(|ui| {
                            ui.row()
                                .h(pill_h)
                                .max_w((win_w - 20.0).max(60.0))
                                .px(10)
                                .gap(6)
                                .rounded(14)
                                .bg(Color::hex(0xFFFFFF).alpha(0.92 * pill_alpha))
                                .border(1, Color::hex(0xE5E9F0).alpha(pill_alpha))
                                .shadow(12, 3, a_card_shadow())
                                .items_center()
                                .children(|ui| {
                                    ui.row()
                                        .w(6)
                                        .h(6)
                                        .rounded(3)
                                        .bg(accent_dot.alpha(pill_alpha))
                                        .children(|_| {});
                                    ui.text(&pill_text)
                                        .text_sm()
                                        .font_semibold()
                                        .text_color(Color::hex(0x14161C).alpha(pill_alpha))
                                        .truncate();
                                });
                        });
                }
                Edge::Top | Edge::Bottom => {
                    let pill_box_w = 240.0_f32.min((win_w - 24.0).max(80.0));
                    let left = (win_w * mid - pill_box_w * 0.5)
                        .clamp(12.0, (win_w - pill_box_w - 12.0).max(12.0));
                    let top = if edge == Edge::Top {
                        12.0
                    } else {
                        (win_h - pill_h - 12.0).max(4.0)
                    };
                    ui.row()
                        .absolute()
                        .left(left)
                        .top(top)
                        .w(pill_box_w)
                        .h(pill_h)
                        .justify_center()
                        .items_center()
                        .children(|ui| {
                            ui.row()
                                .h(pill_h)
                                .max_w(pill_box_w)
                                .px(10)
                                .gap(6)
                                .rounded(14)
                                .bg(Color::hex(0xFFFFFF).alpha(0.92 * pill_alpha))
                                .border(1, Color::hex(0xE5E9F0).alpha(pill_alpha))
                                .shadow(12, 3, a_card_shadow())
                                .items_center()
                                .children(|ui| {
                                    ui.row()
                                        .w(6)
                                        .h(6)
                                        .rounded(3)
                                        .bg(accent_dot.alpha(pill_alpha))
                                        .children(|_| {});
                                    ui.text(&pill_text)
                                        .text_sm()
                                        .font_semibold()
                                        .text_color(Color::hex(0x14161C).alpha(pill_alpha))
                                        .truncate();
                                });
                        });
                }
            }
        }
    });
}

fn paint_edge_glow(p: &mut Painter<'_>, edge: Edge, progress: f32) {
    paint_edge_glow_scoped(p, edge, progress, 0.0, 1.0);
}

fn paint_edge_glow_scoped(
    p: &mut Painter<'_>,
    edge: Edge,
    progress: f32,
    start_ratio: f32,
    end_ratio: f32,
) {
    let (w, h) = p.size();
    if w <= 0.5 || h <= 0.5 {
        return;
    }
    let eased = ease_out_cubic(progress.clamp(0.0, 1.0));
    let cobalt = Color::hex(0x284EF5);
    let sky = Color::hex(0x60A5FA);
    let alpha = (0.28 + 0.72 * eased).clamp(0.0, 1.0);
    let span_ratio = 0.24 + 0.72 * eased;
    let s0 = start_ratio.clamp(0.0, 0.95);
    let s1 = end_ratio.clamp((s0 + 0.05).min(1.0), 1.0);

    match edge {
        Edge::Left | Edge::Right => {
            let is_left = edge == Edge::Left;
            let seg_y0 = h * s0;
            let seg_h = (h * (s1 - s0)).max(24.0_f32.min(h)).min(h);
            let bar_h = (seg_h * span_ratio).max(40.0_f32.min(seg_h)).min(seg_h);
            let top = (seg_y0 + (seg_h - bar_h) * 0.5).clamp(0.0, (h - bar_h).max(0.0));
            let aura_w = EDGE_GLOW_STRIP_THICKNESS.min(w);
            let aura_x = if is_left { 0.0 } else { (w - aura_w).max(0.0) };
            let aura_rect = Rect::new(aura_x, top, aura_w, bar_h);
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
            let seg_x0 = w * s0;
            let seg_w = (w * (s1 - s0)).max(24.0_f32.min(w)).min(w);
            let bar_w = (seg_w * span_ratio).max(40.0_f32.min(seg_w)).min(seg_w);
            let left = (seg_x0 + (seg_w - bar_w) * 0.5).clamp(0.0, (w - bar_w).max(0.0));
            let aura_h = EDGE_GLOW_STRIP_THICKNESS.min(h);
            let aura_y = if is_top { 0.0 } else { (h - aura_h).max(0.0) };
            let aura_rect = Rect::new(left, aura_y, bar_w, aura_h);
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
}

// ---------------------------------------------------------------------------
// Clickable Exit Return Light Strip on Adjacent Local Monitor (e.g. A's Right edge)
// ---------------------------------------------------------------------------

pub(crate) fn slide_return_strip_window() -> Window {
    Window::named("unbezel_slide_return_strip")
}

/// Computes the exact window bounds of the clickable cobalt exit return light strip along
/// `exit_edge` of `exit_monitor_bounds`, centered on `anchor_frac` (`0.0..=1.0`).
pub(crate) fn compute_return_strip_window_bounds(
    exit_edge: Edge,
    exit_monitor_bounds: Rect,
    anchor_frac: f32,
    expanded: bool,
) -> Rect {
    let mon_w = exit_monitor_bounds.w.max(320.0);
    let mon_h = exit_monitor_bounds.h.max(240.0);
    let anchor = if anchor_frac.is_finite() {
        anchor_frac.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let margin = 16.0;
    match exit_edge {
        Edge::Right | Edge::Left => {
            let span = RETURN_STRIP_SPAN_PX.min((mon_h - margin * 2.0).max(80.0));
            let thick = if expanded {
                RETURN_STRIP_EXPANDED_W_PX.min((mon_w - 24.0).max(RETURN_STRIP_IDLE_THICK_PX))
            } else {
                RETURN_STRIP_IDLE_THICK_PX
            };
            let min_y = exit_monitor_bounds.y + margin;
            let max_y = (exit_monitor_bounds.y + mon_h - span - margin).max(min_y);
            let y = (exit_monitor_bounds.y + mon_h * anchor - span * 0.5).clamp(min_y, max_y);
            let x = if exit_edge == Edge::Right {
                exit_monitor_bounds.x + mon_w - thick
            } else {
                exit_monitor_bounds.x
            };
            Rect::new(x.round(), y.round(), thick.round(), span.round())
        }
        Edge::Top | Edge::Bottom => {
            let span = RETURN_STRIP_SPAN_PX.min((mon_w - margin * 2.0).max(80.0));
            let thick = if expanded {
                RETURN_STRIP_EXPANDED_H_PX.min((mon_h - 24.0).max(RETURN_STRIP_IDLE_THICK_PX))
            } else {
                RETURN_STRIP_IDLE_THICK_PX
            };
            let min_x = exit_monitor_bounds.x + margin;
            let max_x = (exit_monitor_bounds.x + mon_w - span - margin).max(min_x);
            let x = (exit_monitor_bounds.x + mon_w * anchor - span * 0.5).clamp(min_x, max_x);
            let y = if exit_edge == Edge::Bottom {
                exit_monitor_bounds.y + mon_h - thick
            } else {
                exit_monitor_bounds.y
            };
            Rect::new(x.round(), y.round(), span.round(), thick.round())
        }
    }
}

/// Non-focus-stealing clickable overlay window options for the cobalt exit return light strip.
pub(crate) fn slide_return_strip_window_options(bounds: Rect) -> Options {
    crate::desktop_window("Unbezel 还原屏幕")
        .size(bounds.w, bounds.h)
        .position(bounds.x, bounds.y)
        .decorations(false)
        .always_on_top(true)
        .transparent(true)
        .resizable(false)
        .focused(false)
        .skip_taskbar(true)
}

/// Formats the compact clickable action label revealed beside the highlighted cobalt return strip.
pub(crate) fn format_return_strip_label(device_name: &str) -> String {
    let name = device_name.trim();
    if name.is_empty() {
        "收起远程画面".to_owned()
    } else {
        format!("收起 {name}")
    }
}

/// Returns whether an OS global pointer lies inside the proximity band along `exit_edge` on
/// `exit_monitor_bounds` (used to highlight the strip and pause its 3-second countdown).
pub(crate) fn pointer_near_return_strip(
    global_pointer: Option<(f32, f32)>,
    exit_edge: Edge,
    exit_monitor_bounds: Rect,
    anchor_frac: f32,
    expanded: bool,
) -> bool {
    let Some((gx, gy)) = global_pointer else {
        return false;
    };
    let strip = compute_return_strip_window_bounds(exit_edge, exit_monitor_bounds, anchor_frac, expanded);
    let mon = exit_monitor_bounds;
    let tol = 2.0;
    if gx < mon.x - tol
        || gx > mon.x + mon.w + tol
        || gy < mon.y - tol
        || gy > mon.y + mon.h + tol
    {
        return false;
    }
    let inward = if expanded {
        RETURN_STRIP_EXPANDED_W_PX.max(RETURN_STRIP_PROXIMITY_INWARD_PX) + 12.0
    } else {
        RETURN_STRIP_PROXIMITY_INWARD_PX
    };
    let perp_margin = RETURN_STRIP_PROXIMITY_MARGIN_PX;
    match exit_edge {
        Edge::Right => {
            gx >= mon.x + mon.w - inward
                && gy >= strip.y - perp_margin
                && gy <= strip.y + strip.h + perp_margin
        }
        Edge::Left => {
            gx <= mon.x + inward
                && gy >= strip.y - perp_margin
                && gy <= strip.y + strip.h + perp_margin
        }
        Edge::Bottom => {
            let inward_h = if expanded {
                RETURN_STRIP_EXPANDED_H_PX.max(RETURN_STRIP_PROXIMITY_INWARD_PX) + 12.0
            } else {
                RETURN_STRIP_PROXIMITY_INWARD_PX
            };
            gy >= mon.y + mon.h - inward_h
                && gx >= strip.x - perp_margin
                && gx <= strip.x + strip.w + perp_margin
        }
        Edge::Top => {
            let inward_h = if expanded {
                RETURN_STRIP_EXPANDED_H_PX.max(RETURN_STRIP_PROXIMITY_INWARD_PX) + 12.0
            } else {
                RETURN_STRIP_PROXIMITY_INWARD_PX
            };
            gy <= mon.y + inward_h
                && gx >= strip.x - perp_margin
                && gx <= strip.x + strip.w + perp_margin
        }
    }
}

fn pointer_strictly_inside_monitor(global_pointer: Option<(f32, f32)>, bounds: Rect) -> bool {
    let Some((gx, gy)) = global_pointer else {
        return false;
    };
    if bounds.w < 32.0 || bounds.h < 32.0 {
        return false;
    }
    let inset = 4.0;
    gx >= bounds.x + inset
        && gx <= bounds.x + bounds.w - inset
        && gy >= bounds.y + inset
        && gy <= bounds.y + bounds.h - inset
}

/// Actions emitted by [`render_slide_return_strip_window`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SlideReturnStripActions {
    /// User clicked the strip/pill to collapse the remote screen and restore `source_monitor_index`.
    pub(crate) restore_source_monitor: Option<usize>,
    /// Strip expired, source monitor closed, or pointer returned to the source monitor.
    pub(crate) close_strip: bool,
}

/// State for the 3-second clickable cobalt exit return light strip shown on the neighbor monitor
/// (e.g. Monitor A's right edge when crossing from B -> A in `[A | B] - C`).
#[derive(Debug, Clone)]
pub(crate) struct SlideReturnStripState {
    pub(crate) active: bool,
    pub(crate) device_id: String,
    pub(crate) device_name: String,
    pub(crate) source_monitor_index: usize,
    pub(crate) exit_monitor_index: usize,
    pub(crate) exit_edge: Edge,
    pub(crate) anchor_frac: f32,
    pub(crate) exit_monitor_bounds: Rect,
    pub(crate) source_monitor_bounds: Rect,
    pub(crate) remaining: Duration,
    pub(crate) shown_at: Instant,
    pub(crate) last_tick_at: Instant,
    pub(crate) near_since: Option<Instant>,
    pub(crate) highlighted: bool,
    pub(crate) expanded: bool,
    pub(crate) highlight_t: f32,
    pub(crate) placed_bounds: Option<Rect>,
}

impl Default for SlideReturnStripState {
    fn default() -> Self {
        Self {
            active: false,
            device_id: String::new(),
            device_name: String::new(),
            source_monitor_index: 0,
            exit_monitor_index: 0,
            exit_edge: Edge::Right,
            anchor_frac: 0.5,
            exit_monitor_bounds: Rect::new(0.0, 0.0, 1440.0, 900.0),
            source_monitor_bounds: Rect::new(1440.0, 0.0, 1440.0, 900.0),
            remaining: Duration::ZERO,
            shown_at: Instant::now(),
            last_tick_at: Instant::now(),
            near_since: None,
            highlighted: false,
            expanded: false,
            highlight_t: 0.0,
            placed_bounds: None,
        }
    }
}

impl SlideReturnStripState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn show(
        &mut self,
        device_id: String,
        device_name: String,
        source_monitor_index: usize,
        exit_monitor_index: usize,
        exit_edge: Edge,
        anchor_frac: f32,
        exit_monitor_bounds: Rect,
        source_monitor_bounds: Rect,
        now: Instant,
    ) {
        self.active = true;
        self.device_id = device_id;
        self.device_name = device_name;
        self.source_monitor_index = source_monitor_index;
        self.exit_monitor_index = exit_monitor_index;
        self.exit_edge = exit_edge;
        self.anchor_frac = if anchor_frac.is_finite() {
            anchor_frac.clamp(0.0, 1.0)
        } else {
            0.5
        };
        self.exit_monitor_bounds = exit_monitor_bounds;
        self.source_monitor_bounds = source_monitor_bounds;
        self.remaining = RETURN_STRIP_TTL;
        self.shown_at = now;
        self.last_tick_at = now;
        self.near_since = None;
        self.highlighted = false;
        self.expanded = false;
        self.highlight_t = 0.0;
        self.placed_bounds = None;
    }

    pub(crate) fn clear(&mut self) {
        self.active = false;
        self.remaining = Duration::ZERO;
        self.near_since = None;
        self.highlighted = false;
        self.expanded = false;
        self.highlight_t = 0.0;
        self.placed_bounds = None;
    }

    pub(crate) fn window_bounds(&self) -> Rect {
        compute_return_strip_window_bounds(
            self.exit_edge,
            self.exit_monitor_bounds,
            self.anchor_frac,
            self.expanded,
        )
    }

    /// Advances countdown, proximity highlight ("靠近高亮不消失"), and fade-out alpha.
    /// Returns `Some(alpha)` while visible (`0.0..=1.0`), or `None` when the strip should close.
    pub(crate) fn tick(
        &mut self,
        now: Instant,
        ui_pointer: Option<(f32, f32)>,
        global_pointer: Option<(f32, f32)>,
        source_still_visible: bool,
    ) -> Option<f32> {
        if !self.active || !source_still_visible {
            self.clear();
            return None;
        }
        if ui_pointer.is_none()
            && pointer_strictly_inside_monitor(global_pointer, self.source_monitor_bounds)
        {
            self.clear();
            return None;
        }
        let dt = now.saturating_duration_since(self.last_tick_at);
        self.last_tick_at = now;

        let hovered = ui_pointer.is_some();
        let near = hovered
            || pointer_near_return_strip(
                global_pointer,
                self.exit_edge,
                self.exit_monitor_bounds,
                self.anchor_frac,
                self.expanded,
            );
        if near {
            self.highlighted = true;
            let since = *self.near_since.get_or_insert(now);
            let settled =
                now.saturating_duration_since(self.shown_at) >= RETURN_STRIP_INITIAL_SETTLE;
            self.expanded = (hovered && settled)
                || now.saturating_duration_since(since) >= RETURN_STRIP_EXPAND_DWELL;
        } else {
            if self.highlighted {
                self.remaining = self.remaining.max(RETURN_STRIP_LEAVE_GRACE);
            }
            self.highlighted = false;
            self.expanded = false;
            self.near_since = None;
            self.remaining = self.remaining.saturating_sub(dt);
            if self.remaining.is_zero() {
                self.clear();
                return None;
            }
        }

        let dt_secs = dt.as_secs_f32().clamp(0.0, 0.05);
        let target_t = if self.highlighted { 1.0 } else { 0.0 };
        if (self.highlight_t - target_t).abs() <= 0.01 {
            self.highlight_t = target_t;
        } else if target_t > self.highlight_t {
            self.highlight_t = (self.highlight_t + dt_secs / RETURN_STRIP_HIGHLIGHT_SECS).min(1.0);
        } else {
            self.highlight_t = (self.highlight_t - dt_secs / RETURN_STRIP_HIGHLIGHT_SECS).max(0.0);
        }

        let fade_alpha = if self.highlighted || self.remaining >= RETURN_STRIP_FADE_OUT {
            1.0
        } else {
            (self.remaining.as_secs_f32() / RETURN_STRIP_FADE_OUT.as_secs_f32()).clamp(0.0, 1.0)
        };
        Some(fade_alpha)
    }
}

/// Renders the clickable cobalt exit return light strip on the adjacent local monitor.
#[allow(clippy::too_many_lines)]
pub(crate) fn render_slide_return_strip_window(
    ui: &mut Ui<'_>,
    state: &mut SlideReturnStripState,
    source_still_visible: bool,
) -> SlideReturnStripActions {
    let mut actions = SlideReturnStripActions::default();
    let now = Instant::now();
    let os_monitors: Vec<Rect> = ui.monitors().iter().map(|m| m.bounds).collect();
    if !os_monitors.is_empty() {
        state.exit_monitor_bounds = resolve_logical_monitor_bounds(
            &os_monitors,
            state.exit_monitor_index,
            state.exit_monitor_bounds,
        );
        state.source_monitor_bounds = resolve_logical_monitor_bounds(
            &os_monitors,
            state.source_monitor_index,
            state.source_monitor_bounds,
        );
    }

    let pointer = ui.pointer();
    #[cfg(not(test))]
    let global_pointer = phone_drawer_global_pointer(ui);
    #[cfg(test)]
    let global_pointer: Option<(f32, f32)> = None;

    let Some(alpha) = state.tick(now, pointer, global_pointer, source_still_visible) else {
        actions.close_strip = true;
        return actions;
    };

    let desired_bounds = state.window_bounds();
    if state.placed_bounds != Some(desired_bounds) {
        ui.set_window_size(desired_bounds.w, desired_bounds.h);
        ui.set_window_position(desired_bounds.x, desired_bounds.y);
        state.placed_bounds = Some(desired_bounds);
    }

    let (win_w, win_h) = ui.window_size();
    let exit_edge = state.exit_edge;
    let highlight_t = ease_out_cubic(state.highlight_t);
    let remaining_frac = if state.highlighted {
        1.0
    } else {
        (state.remaining.as_secs_f32() / RETURN_STRIP_TTL.as_secs_f32()).clamp(0.0, 1.0)
    };
    let label = format_return_strip_label(&state.device_name);
    let expanded = state.expanded;
    let mut clicked = false;

    ui.stack().w(win_w).h(win_h).children(|ui| {
        let strip_resp = ui
            .canvas(win_w, win_h)
            .track_pointer()
            .aria_label("还原屏幕光带")
            .paint(move |p| {
                paint_return_strip_glow(p, exit_edge, highlight_t, alpha, remaining_frac);
            });
        if strip_resp.clicked() {
            clicked = true;
        }

        if expanded {
            let pill_h = 30.0_f32;
            let pill_alpha = (0.45 + 0.55 * highlight_t) * alpha;
            let cobalt = Color::hex(0x284EF5);
            let pill_theme = Theme {
                control_height_sm: pill_h,
                radius: 12.0,
                font_size_sm: 12.5,
                ..ui.theme()
            };
            let render_pill = |ui: &mut Ui<'_>| -> bool {
                let mut hit = false;
                ui.with_theme(pill_theme, |ui| {
                    let (btn_hit, row_resp) = ui
                        .row()
                        .h(pill_h)
                        .px(10)
                        .gap(6)
                        .rounded(12)
                        .bg(Color::hex(0xFFFFFF).alpha(0.95 * pill_alpha))
                        .border(1, cobalt.alpha(0.65 * pill_alpha))
                        .shadow(14, 3, a_card_shadow())
                        .items_center()
                        .children_with_response(|ui| {
                            ui.row()
                                .w(6)
                                .h(6)
                                .rounded(3)
                                .bg(cobalt.alpha(pill_alpha))
                                .children(|_| {});
                            ui.button(&label)
                                .ghost()
                                .small()
                                .tooltip("点击收起远端画面并还原原显示器")
                                .clicked()
                        });
                    hit = btn_hit || row_resp.clicked();
                });
                hit
            };

            match exit_edge {
                Edge::Right => {
                    let top = ((win_h - pill_h) * 0.5).max(4.0);
                    let box_w = (win_w - 18.0).max(80.0);
                    ui.row()
                        .absolute()
                        .left(4)
                        .top(top)
                        .w(box_w)
                        .h(pill_h)
                        .justify_end()
                        .items_center()
                        .children(|ui| {
                            if render_pill(ui) {
                                clicked = true;
                            }
                        });
                }
                Edge::Left => {
                    let top = ((win_h - pill_h) * 0.5).max(4.0);
                    let box_w = (win_w - 18.0).max(80.0);
                    ui.row()
                        .absolute()
                        .left(14)
                        .top(top)
                        .w(box_w)
                        .h(pill_h)
                        .justify_start()
                        .items_center()
                        .children(|ui| {
                            if render_pill(ui) {
                                clicked = true;
                            }
                        });
                }
                Edge::Top | Edge::Bottom => {
                    let top = if exit_edge == Edge::Top {
                        14.0
                    } else {
                        (win_h - pill_h - 14.0).max(4.0)
                    };
                    ui.row()
                        .absolute()
                        .left(0)
                        .top(top)
                        .w(win_w)
                        .h(pill_h)
                        .justify_center()
                        .items_center()
                        .children(|ui| {
                            if render_pill(ui) {
                                clicked = true;
                            }
                        });
                }
            }
        }
    });

    if pointer.is_some() {
        ui.set_cursor(CursorIcon::Pointer);
    }

    if clicked {
        let src_mon = state.source_monitor_index;
        state.clear();
        actions.restore_source_monitor = Some(src_mon);
        actions.close_strip = true;
        return actions;
    }

    ui.request_repaint_after(Duration::from_millis(32));
    actions
}

fn paint_return_strip_glow(
    p: &mut Painter<'_>,
    exit_edge: Edge,
    highlight_t: f32,
    alpha: f32,
    remaining_frac: f32,
) {
    let (w, h) = p.size();
    if w <= 0.5 || h <= 0.5 || alpha <= 0.005 {
        return;
    }
    let cobalt = Color::hex(0x284EF5);
    let sky = Color::hex(0x60A5FA);
    let bright = Color::hex(0x93C5FD);
    let core_thick = 5.0 + 2.5 * highlight_t;
    let aura_thick = 16.0 + 6.0 * highlight_t;
    let core_alpha = ((0.82 + 0.18 * highlight_t) * alpha).clamp(0.0, 1.0);
    let aura_alpha = ((0.46 + 0.36 * highlight_t) * alpha).clamp(0.0, 1.0);
    let stops = [
        ColorStop::new(cobalt.alpha(0.75 * aura_alpha), 0.0),
        ColorStop::new(sky.alpha(0.38 * aura_alpha), 0.45),
        ColorStop::new(cobalt.alpha(0.0), 1.0),
    ];
    let pad = 6.0;
    let frac = 0.18 + 0.82 * remaining_frac.clamp(0.0, 1.0);
    let (vertical, start_side, angle) = match exit_edge {
        Edge::Left => (true, true, 90.0),
        Edge::Right => (true, false, 270.0),
        Edge::Top => (false, true, 180.0),
        Edge::Bottom => (false, false, 0.0),
    };
    let make_rect = |along_start: f32, along_len: f32, cross_start: f32, cross_len: f32| {
        if vertical {
            Rect::new(cross_start, along_start, cross_len, along_len)
        } else {
            Rect::new(along_start, cross_start, along_len, cross_len)
        }
    };
    let (along_total, cross_total) = if vertical { (h, w) } else { (w, h) };
    let a_thick = aura_thick.min(cross_total);
    let a_cross = if start_side { 0.0 } else { (cross_total - a_thick).max(0.0) };
    p.fill_gradient(
        make_rect(4.0, (along_total - 8.0).max(16.0), a_cross, a_thick),
        4.0,
        GradientShape::Linear(angle),
        &stops,
    );
    let c_thick = core_thick.min(cross_total);
    let c_cross = if start_side { 0.0 } else { (cross_total - c_thick).max(0.0) };
    let full_len = (along_total - pad * 2.0).max(16.0);
    p.rounded(
        make_rect(pad, full_len, c_cross, c_thick),
        c_thick * 0.5,
        cobalt.alpha(0.28 * alpha),
    );
    let active_len = (full_len * frac).min(full_len);
    let active_start = pad + (full_len - active_len) * 0.5;
    p.rounded(
        make_rect(active_start, active_len, c_cross, c_thick),
        c_thick * 0.5,
        cobalt.alpha(core_alpha),
    );
    if highlight_t > 0.05 {
        let inner_t = (c_thick * 0.42).max(1.5);
        let inner_cross = if start_side {
            1.0
        } else {
            (cross_total - inner_t - 1.0).max(0.0)
        };
        p.rounded(
            make_rect(active_start + 2.0, (active_len - 4.0).max(4.0), inner_cross, inner_t),
            inner_t * 0.5,
            bright.alpha(0.72 * highlight_t * alpha),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_proto::{
        DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, MonitorRect, Platform,
    };
    use unbezel_runtime::{StreamTelemetrySnapshot, UspStreamMode};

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
        let mut peer = crate::state::test_hub_peer(
            dev,
            "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff",
            500.0,
            0.0,
            true,
        );
        peer.rtt_ms = 1.0;
        peer.monitors = monitors;
        snap.connected_peers.push(peer);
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
            gpu_surface: None,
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
        saw_demote: bool,
        saw_return: bool,
    }

    impl cpui::App for SlideTestApp {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let actions =
                render_slide_viewport_window(ui, &self.snap, &mut self.state, &mut self.commands);
            self.saw_handoff |= actions.handoff_to_window;
            self.saw_demote |= actions.demote_to_physical;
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
            saw_demote: false,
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
            saw_demote: false,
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
            "可控制",
            "仅查看",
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

        // 4. Test 「返回本机」 button triggers SlidingOut + per-monitor ExitSlideMonitor.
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
                .any(|c| matches!(c, UiCommand::ExitSlideMonitor { monitor_index: 0 }))
        );
    }

    #[test]
    fn edge_glow_window_bounds_and_auto_close() {
        struct GlowApp {
            state: EdgeGlowState,
            closed: bool,
            commands: Vec<UiCommand>,
        }
        impl cpui::App for GlowApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                render_edge_glow_window(ui, &mut self.state, &mut self.closed, &mut self.commands);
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
                    ..EdgeGlowState::default()
                },
                closed: false,
                commands: Vec::new(),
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
    fn return_edge_dwell_enforces_anti_bounce_grace_corner_guard_and_relative_lock() {
        let peer = UiTarget::Peer("win-pc".into());
        let bounds = Rect::new(-1920.0, 0.0, 1920.0, 1080.0);
        let t0 = Instant::now();
        let mut st = SlideViewportState::default();
        let _ = st.begin_slide_in(peer, Edge::Right, bounds, 0, t0);
        st.phase = SlidePhase::Active;
        st.anim_t = 1.0;

        // 1. Immediately after entry near Left (entry_edge = Right.opposite()), dwelling at x=1
        //    must NOT trigger return until pointer moves > 80 px inward (anti-bounce).
        assert!(!st.return_edge_armed);
        assert_eq!(
            st.update_return_edge_dwell(t0 + Duration::from_millis(200), Some((1.0, 500.0)), 1920.0, 1080.0),
            (false, None)
        );
        assert!(!st.return_edge_armed);

        // Moving only 40 px inward is still below RETURN_EDGE_ARM_INWARD_PX (80 px).
        assert_eq!(
            st.update_return_edge_dwell(t0 + Duration::from_millis(220), Some((40.0, 500.0)), 1920.0, 1080.0),
            (false, None)
        );
        assert!(!st.return_edge_armed);

        // 2. Moving > 80 px inward arms return-edge detection cleanly.
        assert_eq!(
            st.update_return_edge_dwell(t0 + Duration::from_millis(240), Some((100.0, 500.0)), 1920.0, 1080.0),
            (false, None)
        );
        assert!(st.return_edge_armed);

        // 3. Even after arming, post-entry settle grace (750 ms) blocks immediate bounce-back.
        let (trig_grace, rem_grace) = st.update_return_edge_dwell(
            t0 + Duration::from_millis(400),
            Some((1.0, 500.0)),
            1920.0,
            1080.0,
        );
        assert!(!trig_grace);
        assert!(rem_grace.is_some());

        // 4. Corner guard (< 56 px from top/bottom) suppresses return even past grace.
        assert_eq!(
            st.update_return_edge_dwell(
                t0 + Duration::from_millis(900),
                Some((1.0, 20.0)),
                1920.0,
                1080.0,
            ),
            (false, None)
        );

        // 5. Past post-entry grace (750 ms), returning within <= 3 px starts 220 ms dwell timer.
        let t_dwell = t0 + Duration::from_millis(900);
        let (trig1, rem1) = st.update_return_edge_dwell(t_dwell, Some((2.0, 500.0)), 1920.0, 1080.0);
        assert!(!trig1);
        assert!(rem1.is_some());

        let (trig2, rem2) = st.update_return_edge_dwell(
            t_dwell + Duration::from_millis(120),
            Some((1.0, 500.0)),
            1920.0,
            1080.0,
        );
        assert!(!trig2);
        assert!(rem2.is_some());

        // 6. Relative pointer lock or active mouse drag suppresses return-edge dwell completely.
        st.viewer.relative_pointer_lock = true;
        assert_eq!(
            st.update_return_edge_dwell(
                t_dwell + Duration::from_millis(300),
                Some((0.0, 500.0)),
                1920.0,
                1080.0,
            ),
            (false, None)
        );
        st.viewer.relative_pointer_lock = false;
        st.viewer.drag_left_down = true;
        assert_eq!(
            st.update_return_edge_dwell(
                t_dwell + Duration::from_millis(320),
                Some((0.0, 500.0)),
                1920.0,
                1080.0,
            ),
            (false, None)
        );
        st.viewer.drag_left_down = false;

        // 7. After unlocking, fresh dwell of >= 220 ms at <= 3 px triggers return.
        let t_dwell2 = t0 + Duration::from_millis(1_300);
        let (trig3, _) = st.update_return_edge_dwell(t_dwell2, Some((0.0, 500.0)), 1920.0, 1080.0);
        assert!(!trig3);
        let (trig4, rem4) = st.update_return_edge_dwell(
            t_dwell2 + Duration::from_millis(225),
            Some((0.0, 500.0)),
            1920.0,
            1080.0,
        );
        assert!(trig4, "220ms dwell at return_edge after grace & arming must trigger return");
        assert!(rem4.is_none());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn dual_monitor_windows_slide_crosses_internal_seam_before_outer_return_or_chain() {
        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, MonitorRect,
            Platform,
        };
        use unbezel_transport::ConnectionPath;

        let dual_display = DisplaySpec {
            pixel_width: 5120,
            pixel_height: 1440,
            physical_width_mm: 1200.0,
            physical_height_mm: 336.0,
            scale_factor: 1.0,
        };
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
                width: 2560,
                height: 1440,
            },
        ];
        let win2_display = DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0);
        let snap = AppSnapshot {
            local_device: Some(DeviceInfo::new(
                DeviceId::new("mac"),
                "Mac",
                Platform::MacOs,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 16.0, 2.0),
                DeviceCapabilities::desktop_full(),
            )),
            connected_peers: vec![
                {
                    let mut p = crate::state::test_hub_peer(
                        DeviceInfo::new(
                            DeviceId::new("win1"),
                            "Win1",
                            Platform::Windows,
                            DeviceRole::Control,
                            dual_display,
                            DeviceCapabilities::desktop_full(),
                        ),
                        "fp-win1",
                        -1200.0,
                        0.0,
                        true,
                    );
                    p.monitors = monitors.clone();
                    p.rtt_ms = 8.0;
                    p.remote_addr = "192.168.1.2:443".to_owned();
                    p.generation = 1;
                    p.connection_path = ConnectionPath::default();
                    p
                },
                {
                    let mut p = crate::state::test_hub_peer(
                        DeviceInfo::new(
                            DeviceId::new("win2"),
                            "Win2",
                            Platform::Windows,
                            DeviceRole::Control,
                            win2_display,
                            DeviceCapabilities::desktop_full(),
                        ),
                        "fp-win2",
                        -1200.0 - win2_display.physical_width_mm,
                        0.0,
                        true,
                    );
                    p.rtt_ms = 8.0;
                    p.remote_addr = "192.168.1.3:443".to_owned();
                    p.generation = 1;
                    p.connection_path = ConnectionPath::default();
                    p
                },
            ],
            slide_screen_peers: vec!["fp-win1".to_owned(), "fp-win2".to_owned()],
            ..AppSnapshot::default()
        };

        let t0 = Instant::now();
        let mut st = SlideViewportState::default();
        // Slide Left into Win1 -> starts on rightmost monitor (index 1).
        let _ = st.begin_slide_in_with_hub_stream_ex(
            UiTarget::Peer("win1".into()),
            Edge::Left,
            Edge::Left,
            1,
            false,
            false,
            false,
            Rect::new(0.0, 0.0, 1920.0, 1080.0),
            0,
            t0,
        );
        st.phase = SlidePhase::Active;
        st.anim_t = 1.0;

        // Move inward, then push Left from Win1 monitor 1 -> crosses internally to Win1 monitor 0 (75 ms)!
        let _ = st.update_slide_edge_crossing(
            t0 + Duration::from_millis(350),
            Some((1200.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        let (a0, rem0) = st.update_slide_edge_crossing(
            t0 + Duration::from_millis(360),
            Some((1.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        assert_eq!(a0, None);
        assert!(rem0.is_some());
        let (a1, _) = st.update_slide_edge_crossing(
            t0 + Duration::from_millis(440),
            Some((1.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        assert_eq!(
            a1,
            Some(SlideEdgeAction::SwitchMonitor {
                next_index: 0,
                push_edge: Edge::Left,
                mapped_frac: 540.0 / 1079.0,
            })
        );

        // Now on Win1 monitor 0 (leftmost), pushing Right crosses back to Win1 monitor 1 (NOT exiting to Mac!).
        st.viewer.display_index = 0;
        st.entry_edge = Edge::Right;
        st.return_edge_armed = false;
        st.monitor_switched_at = Some(t0 + Duration::from_millis(440));
        let _ = st.update_slide_edge_crossing(
            t0 + Duration::from_millis(800),
            Some((900.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        let _ = st.update_slide_edge_crossing(
            t0 + Duration::from_millis(810),
            Some((1918.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        let (a_back_mon, _) = st.update_slide_edge_crossing(
            t0 + Duration::from_millis(890),
            Some((1918.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        assert!(matches!(
            a_back_mon,
            Some(SlideEdgeAction::SwitchMonitor {
                next_index: 1,
                push_edge: Edge::Right,
                ..
            })
        ));

        // On Win1 monitor 0 (leftmost), pushing Left (outer edge touching chained Win2!) triggers CrossOuterEdge!
        let _ = st.update_slide_edge_crossing(
            t0 + Duration::from_millis(1_000),
            Some((1.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        let (a_chain, _) = st.update_slide_edge_crossing(
            t0 + Duration::from_millis(1_230),
            Some((1.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        assert!(matches!(
            a_chain,
            Some(SlideEdgeAction::CrossOuterEdge {
                push_edge: Edge::Left,
                ..
            })
        ));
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
            saw_demote: false,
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

    #[test]
    fn bottom_return_edge_succeeds_over_macos_dock_region_via_global_pointer_fallback() {
        let peer = UiTarget::Peer("win-top".into());
        let monitor = Rect::new(0.0, 0.0, 1440.0, 900.0);
        let t0 = Instant::now();
        let mut st = SlideViewportState::default();

        // Windows placed ABOVE MacBook -> dock_edge = Edge::Top, return_edge = Edge::Bottom.
        let _ = st.begin_slide_in_with_hub_stream(peer, Edge::Top, monitor, 0, t0);
        st.phase = SlidePhase::Active;
        st.anim_t = 1.0;

        // Move inward into the middle of the Windows desktop (> 80 px above bottom entry edge)
        // after post-entry settle grace.
        let t1 = t0 + POST_ENTRY_OUTER_EDGE_GRACE + Duration::from_millis(50);
        let (arm_pt, ew, eh) = resolve_full_display_edge_pointer(
            Some((720.0, 450.0)),
            Some((720.0, 450.0)),
            Some((0.0, 0.0)),
            1440.0,
            830.0, // simulated Dock-constrained window height
            monitor,
        );
        assert_eq!((ew, eh), (1440.0, 900.0));
        let (triggered, _) = st.update_return_edge_dwell(t1, arm_pt, ew, eh);
        assert!(!triggered);
        assert!(st.return_edge_armed);

        // User moves cursor down into the center macOS Dock region (x = 720, y = 899):
        // AppKit stops sending window mouseMoved (`ui_pointer = None`), but OS global pointer
        // tracks the cursor all the way to the physical bottom edge of the monitor.
        let t2 = t1 + Duration::from_millis(20);
        let (dock_pt, ew, eh) = resolve_full_display_edge_pointer(
            None,
            Some((720.0, 899.0)),
            Some((0.0, 0.0)),
            1440.0,
            830.0,
            monitor,
        );
        assert_eq!(dock_pt, Some((720.0, 899.0)));
        let (triggered, delay) = st.update_return_edge_dwell(t2, dock_pt, ew, eh);
        assert!(!triggered);
        assert!(delay.is_some(), "should start return-edge dwell over Dock");

        // After 220 ms dwell at bottom center (directly over Dock), return triggers cleanly!
        let t3 = t2 + RETURN_EDGE_DWELL;
        let (triggered, _) = st.update_return_edge_dwell(t3, dock_pt, ew, eh);
        assert!(
            triggered,
            "moving down into macOS Dock center must cleanly return from top-docked SlideScreen"
        );

        // Multi-monitor safety: global pointer on a different monitor (x = 1600) must NOT map
        // onto this monitor (0..1440).
        let (other_mon_pt, _, _) = resolve_full_display_edge_pointer(
            None,
            Some((1600.0, 899.0)),
            Some((0.0, 0.0)),
            1440.0,
            900.0,
            monitor,
        );
        assert_eq!(other_mon_pt, None);
    }

    #[test]
    fn edge_target_pill_formats_variants_and_drag_edge_dwell_triggers_slide() {
        struct PillGlowApp {
            state: EdgeGlowState,
            closed: bool,
            cmds: Vec<UiCommand>,
        }
        impl cpui::App for PillGlowApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                render_edge_glow_window(ui, &mut self.state, &mut self.closed, &mut self.cmds);
            }
        }

        assert_eq!(format_edge_target_pill("", false, false, false), "");
        assert_eq!(
            format_edge_target_pill("MacBook Pro", false, false, false),
            "→ MacBook Pro"
        );
        assert_eq!(
            format_edge_target_pill("公司电脑", true, false, false),
            "→ 公司电脑 · 按需接通"
        );
        assert_eq!(
            format_edge_target_pill("书房主机", false, true, false),
            "→ 书房主机 · 唤醒并进入"
        );
        assert_eq!(
            format_edge_target_pill("iPad Pro", false, false, true),
            "→ iPad Pro · 松手投放"
        );

        let t0 = Instant::now();
        let mut glow = EdgeGlowState {
            device_id: "win-1".to_owned(),
            device_name: "办公 Windows".to_owned(),
            edge: Edge::Right,
            progress: 0.5,
            start_ratio: 0.0,
            end_ratio: 0.5,
            file_drag: true,
            ..EdgeGlowState::default()
        };
        let (cmd0, wait0) = glow.poll_file_drag_slide(t0);
        assert!(cmd0.is_none());
        assert!(wait0.is_some());

        let (cmd1, _) = glow.poll_file_drag_slide(t0 + DRAG_EDGE_SLIDE_DWELL);
        assert!(matches!(
            cmd1,
            Some(UiCommand::TriggerDragEdgeSlide { ref device_id, edge: Edge::Right })
                if device_id == "win-1"
        ));
        // Must not fire twice for the same drag dwell.
        let (cmd2, _) = glow.poll_file_drag_slide(t0 + DRAG_EDGE_SLIDE_DWELL + Duration::from_millis(50));
        assert!(cmd2.is_none());

        // Offscreen render with frosted target pill stays cleanly within expanded portal window.
        let monitor = Rect::new(0.0, 0.0, 1440.0, 900.0);
        let bounds = compute_edge_glow_portal_window_bounds(Edge::Right, monitor, true);
        assert!(bounds.w >= 200.0);
        let mut app = PillGlowApp {
            state: glow,
            closed: false,
            cmds: Vec::new(),
        };
        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let mut surface = cpui::Offscreen::new(bounds.w, bounds.h, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);
        assert!(
            ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.value() == Some("→ 办公 Windows · 松手投放")
                    || n.label() == Some("→ 办公 Windows · 松手投放"))
        );
    }

    #[test]
    fn hud_demote_to_physical_and_viewer_handoff_back_to_slide_are_lossless() {
        let mut snap = make_peer_snap("win-desk", "办公 Windows", Platform::Windows, Vec::new());
        // Physical Desk peer temporarily promoted into slide-in -> can demote back to physical!
        snap.connected_peers[0].can_demote_to_physical = true;
        let peer = UiTarget::Peer("win-desk".into());
        let bounds = Rect::new(0.0, 0.0, 1280.0, 720.0);

        let mut app = SlideTestApp {
            snap,
            state: SlideViewportState::default(),
            commands: Vec::new(),
            last_actions: SlideViewportActions::default(),
            saw_handoff: false,
            saw_demote: false,
            saw_return: false,
        };
        let cmds = app
            .state
            .begin_slide_in(peer.clone(), Edge::Right, bounds, 0, Instant::now());
        let req_id = cmds
            .iter()
            .find_map(|c| match c {
                UiCommand::StartUspStream { request_id, .. } => Some(*request_id),
                _ => None,
            })
            .unwrap();
        app.state
            .on_usp_started(req_id, 42, &peer, UspStreamMode::HybridAdaptive);
        app.state
            .on_usp_frame(make_frame(peer.clone(), req_id, 42, 320, 180));
        app.state.phase = SlidePhase::Active;
        app.state.anim_t = 1.0;

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(1280.0, 720.0, 1.0).unwrap();
        ctx.input.pointer = Some((640.0, 6.0));
        app.state.hud_reveal_t = 1.0;
        for _ in 0..2 {
            ctx.frame(&mut surface, &mut app);
        }

        // Click 「放回原屏」 -> emits DemoteTargetToPhysical without EmergencyEscape or FocusLeave!
        app.commands.clear();
        app.saw_demote = false;
        click_label(&mut ctx, &mut surface, &mut app, "放回原屏");
        assert!(app.saw_demote);
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::DemoteTargetToPhysical { device_id } if device_id == "win-desk"
        )));
        assert!(
            !app.commands
                .iter()
                .any(|c| matches!(c, UiCommand::EmergencyEscape))
        );
        assert!(
            !app.commands.iter().any(|c| matches!(
                c,
                UiCommand::SetRemoteWindowControl { target: None, .. }
            )),
            "demoting to physical must never emit SetRemoteWindowControl(None) / FocusLeave"
        );

        // Standalone viewer -> 「切为滑入」 handoff_from_viewer preserves live session with zero stop!
        let mut standalone = RemoteViewerState::default();
        let _ = app.state.handoff_to_viewer(&mut standalone);
        assert_eq!(standalone.active_stream_session_id, Some(42));
        let back_cmds = app.state.handoff_from_viewer(
            &mut standalone,
            Edge::Right,
            bounds,
            0,
            SlidePresentation::FullDisplay,
            0.46,
            0.5,
            Instant::now(),
        );
        assert!(
            !back_cmds
                .iter()
                .any(|c| matches!(c, UiCommand::StopUspStream { .. }))
        );
        assert_eq!(app.state.phase, SlidePhase::SlidingIn);
        assert_eq!(app.state.viewer.active_stream_session_id, Some(42));
        assert!(app.state.viewer.last_frame.is_some());
    }

    #[test]
    fn auto_audio_follow_unmutes_full_slide_in_mutes_on_exit_and_respects_override_and_phone_drawer() {
        let mut snap = make_peer_snap("win-audio", "办公 Windows", Platform::Windows, Vec::new());
        snap.slide_audio_follow = true;
        let peer = UiTarget::Peer("win-audio".into());
        let bounds = Rect::new(0.0, 0.0, 1280.0, 720.0);
        let t0 = Instant::now();

        let mut st = SlideViewportState::default();
        let _ = st.begin_slide_in(peer.clone(), Edge::Right, bounds, 0, t0);
        st.viewer.active_stream_session_id = Some(99);
        st.viewer.audio_muted = true;

        // Entering FullDisplay slide-in with slide_audio_follow ON -> auto unmutes!
        let enter_cmd = st.apply_slide_audio_follow(&snap, true);
        assert!(matches!(
            enter_cmd,
            Some(UiCommand::SetUspAudioMuted {
                session_id: Some(99),
                muted: false
            })
        ));
        assert!(!st.viewer.audio_muted);
        assert!(st.audio_follow_active);

        // Exiting via begin_slide_out -> auto mutes outgoing audio!
        let exit_cmds = st.begin_slide_out(t0 + Duration::from_millis(500));
        assert!(exit_cmds.iter().any(|c| matches!(
            c,
            UiCommand::SetUspAudioMuted {
                session_id: Some(99),
                muted: true
            }
        )));
        assert!(st.viewer.audio_muted);

        // Manual mute override prevents automatic unmute on re-enter.
        st.viewer.user_muted_override = true;
        assert!(st.apply_slide_audio_follow(&snap, true).is_none());
        assert!(st.viewer.audio_muted);

        // PhoneDrawer keeps manual mute state untouched.
        st.viewer.user_muted_override = false;
        st.configure_presentation(SlidePresentation::PhoneDrawer, 0.45, 0.5, t0);
        assert!(st.apply_slide_audio_follow(&snap, true).is_none());
        assert!(st.viewer.audio_muted);
    }

    #[test]
    fn begin_slide_out_for_demote_never_emits_focus_leave_even_after_final_reset() {
        let peer = UiTarget::Peer("win-lan".into());
        let bounds = Rect::new(0.0, 0.0, 1440.0, 900.0);
        let t0 = Instant::now();

        let mut st = SlideViewportState::default();
        let _ = st.begin_slide_in(peer.clone(), Edge::Right, bounds, 0, t0);
        st.phase = SlidePhase::Active;
        st.viewer.active_stream_session_id = Some(88);
        st.viewer.kb_passthrough_active = true;
        st.viewer.kb_passthrough_target = Some(peer);
        st.viewer.drag_left_down = true;
        st.viewer.relative_pointer_lock = true;

        // Lossless demote slide-out clears local control tracking without sending FocusLeave.
        let demote_cmds = st.begin_slide_out_for_demote(t0 + Duration::from_millis(50));
        assert!(st.demoting_to_physical);
        assert_eq!(st.phase, SlidePhase::SlidingOut);
        assert!(!st.viewer.kb_passthrough_active);
        assert!(st.viewer.kb_passthrough_target.is_none());
        assert!(
            !demote_cmds.iter().any(|c| matches!(
                c,
                UiCommand::SetRemoteWindowControl { .. }
                    | UiCommand::SetRemoteWindowRelativeLock { .. }
                    | UiCommand::RemoteMouseButton { .. }
            )),
            "begin_slide_out_for_demote must preserve remote lease without sending FocusLeave: {demote_cmds:?}"
        );

        // Final reset when slide-out completes stops the stream but STILL emits zero FocusLeave.
        let reset_cmds = st.reset();
        assert!(!st.demoting_to_physical);
        assert!(
            reset_cmds
                .iter()
                .any(|c| matches!(c, UiCommand::StopUspStream { session_id: Some(88) }))
        );
        assert!(
            !reset_cmds.iter().any(|c| matches!(
                c,
                UiCommand::SetRemoteWindowControl { .. }
            )),
            "reset after demote must not send SetRemoteWindowControl(None) / FocusLeave: {reset_cmds:?}"
        );
    }

    #[test]
    fn slide_viewport_delayed_prewarm_stop_does_not_clear_newer_starting_attempt() {
        let peer_id = "slide-prewarm-m4-peer";
        let peer = UiTarget::Peer(peer_id.into());
        let bounds = Rect::new(0.0, 0.0, 1440.0, 900.0);
        let t0 = Instant::now();
        let mut st = SlideViewportState::default();

        // Attempt A: hub allocates req_a, pre-warms, and starts session 501.
        let req_a = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        unbezel_runtime::hub::record_usp_prewarm_request_id(peer_id, req_a);
        let _ = st.attach_hub_prewarm(peer.clone(), Edge::Right, bounds, 0);
        st.on_usp_started(req_a, 501, &peer, UspStreamMode::HybridAdaptive);
        assert_eq!(st.viewer.active_stream_session_id, Some(501));

        // Attempt A stops locally, and hub immediately launches Attempt B (`req_b > req_a`).
        let _ = st.viewer.stop_stream();
        let req_b = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        unbezel_runtime::hub::record_usp_prewarm_request_id(peer_id, req_b);
        let _ = st.begin_slide_in_with_hub_stream_ex(
            peer.clone(),
            Edge::Right,
            Edge::Right,
            0,
            false,
            false,
            false,
            bounds,
            0,
            t0,
        );
        assert_eq!(st.viewer.stream_status, UspStreamStatus::Starting);
        assert_eq!(st.viewer.active_stream_session_id, None);
        let owner_b = st
            .viewer
            .viewer_presentation_owner
            .expect("attempt B must hold a fresh presentation owner token");

        // Delayed stop from Attempt A arrives while Attempt B is STILL `Starting (session_id=None)`:
        // must be ignored so Attempt B stays Starting, keeps its owner token, and adopts Started(B).
        st.on_usp_stopped(
            req_a,
            Some(501),
            &peer,
            Some("delayed prewarm retreat".into()),
            false,
        );
        assert_eq!(st.viewer.stream_status, UspStreamStatus::Starting);
        assert_eq!(st.viewer.viewer_presentation_owner, Some(owner_b));

        st.on_usp_started(req_b, 502, &peer, UspStreamMode::HybridAdaptive);
        assert_eq!(st.viewer.stream_status, UspStreamStatus::Streaming);
        assert_eq!(st.viewer.active_stream_session_id, Some(502));
        let _ = st.viewer.stop_stream();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn occupied_return_edge_os_internal_ignored_no_toggle_back_and_chained_peer_still_works() {
        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, MonitorRect,
            Platform,
        };
        use unbezel_transport::ConnectionPath;

        let local_monitors = vec![
            MonitorRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            MonitorRect {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        let mac_display = DisplaySpec::from_diagonal_inches(1920, 1080, 16.0, 2.0);
        let mut snap = make_peer_snap("mac-c", "MacBook", Platform::MacOs, Vec::new());
        snap.local_monitors = local_monitors;
        snap.local_device = Some(DeviceInfo::new(
            DeviceId::new("win-dual"),
            "Windows Dual",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec {
                pixel_width: 3840,
                pixel_height: 1080,
                physical_width_mm: 1000.0,
                physical_height_mm: 300.0,
                scale_factor: 1.0,
            },
            DeviceCapabilities::desktop_full(),
        ));
        snap.connected_peers[0].origin_x_mm = 1000.0;
        snap.connected_peers[0].origin_y_mm = 0.0;
        snap.connected_peers[0].device.display = mac_display;
        snap.slide_screen_peers.push("mac-c".to_owned());

        // 1. OS-internal classification on Monitor 1 (Right monitor of [A | B]).
        assert!(is_local_edge_internal(&snap, 1, Edge::Left, 0.5));
        assert!(!is_local_edge_internal(&snap, 1, Edge::Right, 0.5));
        assert!(is_local_return_edge_occupied(&snap, 1, Edge::Left));
        assert!(!is_local_return_edge_occupied(&snap, 0, Edge::Left));

        let t0 = Instant::now();
        let mut st = SlideViewportState::default();
        let _ = st.begin_slide_in_with_hub_stream_ex(
            UiTarget::Peer("mac-c".into()),
            Edge::Right,
            Edge::Right,
            0,
            false,
            true,
            false,
            Rect::new(1920.0, 0.0, 1920.0, 1080.0),
            1,
            t0,
        );
        st.phase = SlidePhase::Active;
        st.anim_t = 1.0;

        // Move > 80px inward past post-entry grace to arm outer edges.
        let t_armed = t0 + POST_ENTRY_OUTER_EDGE_GRACE + Duration::from_millis(50);
        let _ = st.update_slide_edge_crossing(
            t_armed,
            Some((960.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        assert!(st.return_edge_armed);

        // 2. P0 OS-Internal Priority: dwelling on Monitor 1's Left seam (A | B) MUST NOT stick or close B!
        let (left_act0, left_wait0) = st.update_slide_edge_crossing(
            t_armed + Duration::from_millis(10),
            Some((1.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        assert_eq!((left_act0, left_wait0), (None, None));
        let (left_act1, left_wait1) = st.update_slide_edge_crossing(
            t_armed + Duration::from_millis(400),
            Some((1.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        assert_eq!((left_act1, left_wait1), (None, None));
        assert_eq!(st.pending_edge_kind, None);

        // 3. Same-edge push on Monitor 1's Right edge with NO chained peer MUST NOT toggle-back.
        let t_push = t_armed + Duration::from_millis(450);
        let (a0, wait0) = st.update_slide_edge_crossing(
            t_push,
            Some((1918.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        assert_eq!((a0, wait0), (None, None));
        assert_eq!(st.pending_edge_kind, None);

        // 4. P3 Chained peer still works when a chained peer sits to the Right of mac-c.
        let mut chained = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("ipad-chain"),
                "iPad",
                Platform::Ios,
                DeviceRole::Control,
                mac_display,
                DeviceCapabilities::desktop_full(),
            ),
            "22".repeat(32),
            1000.0 + mac_display.physical_width_mm,
            0.0,
            true,
        );
        chained.connection_path = ConnectionPath::default();
        snap.connected_peers.push(chained);
        snap.slide_screen_peers.push("ipad-chain".to_owned());

        st.return_edge_armed = true;
        let t_chain = t_push + Duration::from_millis(500);
        let _ = st.update_slide_edge_crossing(
            t_chain,
            Some((1918.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        assert_eq!(st.pending_edge_kind, Some(PendingSlideEdgeKind::ChainPeer));
        let (a_chain, _) = st.update_slide_edge_crossing(
            t_chain + RETURN_EDGE_DWELL + Duration::from_millis(10),
            Some((1918.0, 540.0)),
            1920.0,
            1080.0,
            &snap,
        );
        assert!(matches!(
            a_chain,
            Some(SlideEdgeAction::CrossOuterEdge {
                push_edge: Edge::Right,
                ..
            })
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn slide_return_strip_3s_countdown_proximity_highlight_keep_alive_and_click_restore() {
        struct ReturnStripApp {
            state: SlideReturnStripState,
            source_visible: bool,
            last_actions: SlideReturnStripActions,
            restored_monitor: Option<usize>,
            saw_close: bool,
        }
        impl cpui::App for ReturnStripApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.last_actions =
                    render_slide_return_strip_window(ui, &mut self.state, self.source_visible);
                if let Some(m) = self.last_actions.restore_source_monitor {
                    self.restored_monitor = Some(m);
                }
                if self.last_actions.close_strip {
                    self.saw_close = true;
                }
            }
        }

        let mon_a = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        let mon_b = Rect::new(1920.0, 0.0, 1920.0, 1080.0);
        let t0 = Instant::now();

        // 1. All 4 edge bounds align flush with exit_monitor_bounds (incl. negative origins).
        let neg_mon = Rect::new(-1920.0, -120.0, 1920.0, 1080.0);
        for edge in [Edge::Right, Edge::Left, Edge::Top, Edge::Bottom] {
            let idle = compute_return_strip_window_bounds(edge, neg_mon, 0.5, false);
            let exp = compute_return_strip_window_bounds(edge, neg_mon, 0.5, true);
            match edge {
                Edge::Right => {
                    assert_eq!(idle.x + idle.w, neg_mon.x + neg_mon.w);
                    assert_eq!(exp.x + exp.w, neg_mon.x + neg_mon.w);
                    assert!(exp.w > idle.w);
                }
                Edge::Left => {
                    assert_eq!(idle.x, neg_mon.x);
                    assert_eq!(exp.x, neg_mon.x);
                    assert!(exp.w > idle.w);
                }
                Edge::Bottom => {
                    assert_eq!(idle.y + idle.h, neg_mon.y + neg_mon.h);
                    assert_eq!(exp.y + exp.h, neg_mon.y + neg_mon.h);
                    assert!(exp.h > idle.h);
                }
                Edge::Top => {
                    assert_eq!(idle.y, neg_mon.y);
                    assert_eq!(exp.y, neg_mon.y);
                    assert!(exp.h > idle.h);
                }
            }
        }

        // 2. Proximity highlight pauses the 3-second countdown indefinitely ("靠近高亮不消失").
        let mut strip = SlideReturnStripState::default();
        strip.show(
            "mac-c".into(),
            "MacBook Pro".into(),
            1,
            0,
            Edge::Right,
            0.5,
            mon_a,
            mon_b,
            t0,
        );
        // Far away in Monitor A: counts down 2.0 s -> still visible with ~1.0 s left.
        let a1 = strip.tick(t0 + Duration::from_secs(2), None, Some((400.0, 540.0)), true);
        assert!(a1.is_some());
        assert!(!strip.highlighted);
        assert!(!strip.expanded);

        // Move close to A's right edge (within 56 px): highlights immediately & freezes TTL!
        let t_near = t0 + Duration::from_millis(2_100);
        let a_near = strip.tick(t_near, None, Some((1890.0, 540.0)), true);
        assert!(a_near.is_some());
        assert!(strip.highlighted);
        let rem_frozen = strip.remaining;
        // Stay close for 5 full seconds (past the original 3s TTL!) -> STILL alive, highlighted & expanded!
        let t_stay = t_near + Duration::from_secs(5);
        let a_stay = strip.tick(t_stay, None, Some((1890.0, 540.0)), true);
        assert_eq!(a_stay, Some(1.0));
        assert!(strip.highlighted);
        assert!(strip.expanded);
        assert_eq!(strip.remaining, rem_frozen);

        // Move away from strip -> leaves highlight with >= 1s grace, then expires cleanly!
        let t_away = t_stay + Duration::from_millis(50);
        let a_away = strip.tick(t_away, None, Some((400.0, 540.0)), true);
        assert!(a_away.is_some());
        assert!(!strip.highlighted);
        assert!(!strip.expanded);
        let a_expired = strip.tick(
            t_away + Duration::from_secs(2),
            None,
            Some((400.0, 540.0)),
            true,
        );
        assert_eq!(a_expired, None);
        assert!(!strip.active);

        // 3. Returning cursor strictly back inside Monitor B auto-closes the strip immediately.
        strip.show(
            "mac-c".into(),
            "MacBook Pro".into(),
            1,
            0,
            Edge::Right,
            0.5,
            mon_a,
            mon_b,
            t0,
        );
        let back_in_b = strip.tick(
            t0 + Duration::from_millis(200),
            None,
            Some((2000.0, 540.0)),
            true,
        );
        assert_eq!(back_in_b, None);
        assert!(!strip.active);

        // 4. Offscreen render & click on expanded frosted pill restores source monitor 1.
        let now = Instant::now()
            .checked_sub(Duration::from_millis(300))
            .expect("300ms ago");
        strip.show(
            "mac-c".into(),
            "MacBook Pro".into(),
            1,
            0,
            Edge::Right,
            0.5,
            mon_a,
            mon_b,
            now,
        );
        strip.highlighted = true;
        strip.expanded = true;
        strip.highlight_t = 1.0;
        let bounds = strip.window_bounds();
        let mut app = ReturnStripApp {
            state: strip,
            source_visible: true,
            last_actions: SlideReturnStripActions::default(),
            restored_monitor: None,
            saw_close: false,
        };
        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(bounds.w, bounds.h, 1.0).unwrap();
        ctx.input.pointer = Some((bounds.w * 0.5, bounds.h * 0.5));
        ctx.frame(&mut surface, &mut app);
        ctx.frame(&mut surface, &mut app);
        assert!(!app.saw_close);
        assert_eq!(app.restored_monitor, None);

        click_label(&mut ctx, &mut surface, &mut app, "收起 MacBook Pro");
        assert_eq!(app.restored_monitor, Some(1));
        assert!(app.saw_close);
        assert!(!app.state.active);

        // 4b. Clicking directly on the unexpanded blue cobalt strip also restores source monitor 1.
        let mut strip_idle = SlideReturnStripState::default();
        strip_idle.show(
            "mac-c".into(),
            "MacBook Pro".into(),
            1,
            0,
            Edge::Right,
            0.5,
            mon_a,
            mon_b,
            Instant::now(),
        );
        let idle_bounds = strip_idle.window_bounds();
        let mut idle_app = ReturnStripApp {
            state: strip_idle,
            source_visible: true,
            last_actions: SlideReturnStripActions::default(),
            restored_monitor: None,
            saw_close: false,
        };
        let mut idle_ctx = cpui::Context::new(crate::unbezel_theme());
        let mut idle_surface = cpui::Offscreen::new(idle_bounds.w, idle_bounds.h, 1.0).unwrap();
        idle_ctx.frame(&mut idle_surface, &mut idle_app);
        click_label(&mut idle_ctx, &mut idle_surface, &mut idle_app, "还原屏幕光带");
        assert_eq!(idle_app.restored_monitor, Some(1));
        assert!(idle_app.saw_close);
        assert!(!idle_app.state.active);

        // 5. Collapsed HUD on occupied return edge stays quiet 48×4 whisper handle (no mini-capsule!).
        let mut snap = make_peer_snap("mac-c", "MacBook Pro", Platform::MacOs, Vec::new());
        snap.local_monitors = vec![
            MonitorRect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            },
            MonitorRect {
                x: 1280,
                y: 0,
                width: 1280,
                height: 720,
            },
        ];
        let peer = UiTarget::Peer("mac-c".into());
        let mut vp_app = SlideTestApp {
            snap,
            state: SlideViewportState::default(),
            commands: Vec::new(),
            last_actions: SlideViewportActions::default(),
            saw_handoff: false,
            saw_demote: false,
            saw_return: false,
        };
        let _ = vp_app.state.begin_slide_in_with_hub_stream_ex(
            peer.clone(),
            Edge::Right,
            Edge::Right,
            0,
            false,
            true,
            false,
            Rect::new(1280.0, 0.0, 1280.0, 720.0),
            1,
            Instant::now(),
        );
        vp_app.state.phase = SlidePhase::Active;
        vp_app.state.anim_t = 1.0;
        let mut vp_ctx = cpui::Context::new(crate::unbezel_theme());
        let mut vp_surf = cpui::Offscreen::new(1280.0, 720.0, 1.0).unwrap();
        vp_ctx.input.pointer = Some((640.0, 400.0));
        vp_ctx.frame(&mut vp_surf, &mut vp_app);
        assert!(
            !vp_ctx
                .accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("还原")),
            "collapsed slide viewport must NOT show persistent mini-capsule"
        );
    }

    #[test]
    fn idle_edge_poll_interval_backs_off_to_150ms_on_other_monitor_and_unique_window_titles() {
        let mon_b = Rect::new(1920.0, 0.0, 1920.0, 1080.0);
        assert_eq!(
            idle_edge_poll_interval(Some((100.0, 100.0)), Some((500.0, 500.0)), mon_b),
            None
        );
        assert_eq!(
            idle_edge_poll_interval(None, Some((2500.0, 1079.0)), mon_b),
            Some(Duration::from_millis(32))
        );
        assert_eq!(
            idle_edge_poll_interval(None, None, mon_b),
            Some(Duration::from_millis(32))
        );
        assert_eq!(
            idle_edge_poll_interval(None, Some((500.0, 500.0)), mon_b),
            Some(Duration::from_millis(150))
        );

        assert_ne!(slide_viewport_window_for(0), slide_viewport_window_for(1));
        assert_ne!(
            slide_viewport_window_title(0, SlidePresentation::FullDisplay),
            slide_viewport_window_title(1, SlidePresentation::FullDisplay)
        );
        assert_ne!(
            slide_viewport_window_title(0, SlidePresentation::PhoneDrawer),
            slide_viewport_window_title(1, SlidePresentation::PhoneDrawer)
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn peer_replace_chain_stops_outgoing_stream_and_chained_neighbor_bridges_asleep_wan_fallback() {
        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, MonitorRect,
            Platform,
        };
        use unbezel_transport::ConnectionPath;

        let bounds = Rect::new(1920.0, 0.0, 1920.0, 1080.0);
        let t0 = Instant::now();
        let peer_c = UiTarget::Peer("mac-c".into());
        let peer_e = UiTarget::Peer("linux-e".into());

        // 1. Replacing/chaining an active peer via begin_slide_in_with_hub_stream_ex MUST stop
        //    the outgoing peer's established session (zero background 60fps video/audio leak).
        let mut st = SlideViewportState::default();
        let _ = st.begin_slide_in_with_hub_stream_ex(
            peer_c.clone(),
            Edge::Right,
            Edge::Right,
            0,
            false,
            true,
            false,
            bounds,
            1,
            t0,
        );
        st.on_usp_started(
            unbezel_runtime::USP_PREWARM_REQUEST_ID,
            42,
            &peer_c,
            UspStreamMode::HybridAdaptive,
        );
        st.phase = SlidePhase::Active;
        let chain_cmds = st.begin_slide_in_with_hub_stream_ex(
            peer_e.clone(),
            Edge::Right,
            Edge::Right,
            0,
            true,
            true,
            false,
            bounds,
            1,
            t0 + Duration::from_secs(1),
        );
        assert!(
            chain_cmds
                .iter()
                .any(|c| matches!(c, UiCommand::StopUspStream { session_id: Some(42) })),
            "chaining C -> E must stop C's active session 42: {chain_cmds:?}"
        );

        // 2. attach_hub_prewarm switching away from a parked peer MUST also stop its parked stream.
        st.on_usp_started(
            unbezel_runtime::USP_PREWARM_REQUEST_ID,
            43,
            &peer_e,
            UspStreamMode::HybridAdaptive,
        );
        st.phase = SlidePhase::Hidden;
        let prewarm_cmds = st.attach_hub_prewarm(peer_c.clone(), Edge::Right, bounds, 1);
        assert!(
            prewarm_cmds
                .iter()
                .any(|c| matches!(c, UiCommand::StopUspStream { session_id: Some(43) })),
            "prewarming a different peer must stop parked session 43: {prewarm_cmds:?}"
        );

        // 3. Chained neighbor detection bridges across asleep intermediates, accepts dormant
        //    WAN-reachable peers, and uses slide-edge fallback for vertically offset neighbors.
        let disp = DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0);
        let w_mm = disp.physical_width_mm;
        let h_mm = disp.physical_height_mm;
        let mut snap = make_peer_snap("mac-c", "MacBook C", Platform::MacOs, Vec::new());
        snap.local_monitors = vec![
            MonitorRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            MonitorRect {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        snap.local_device = Some(DeviceInfo::new(
            DeviceId::new("win-dual"),
            "Windows Dual",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec {
                pixel_width: 3840,
                pixel_height: 1080,
                physical_width_mm: 1000.0,
                physical_height_mm: 300.0,
                scale_factor: 1.0,
            },
            DeviceCapabilities::desktop_full(),
        ));
        snap.connected_peers[0].device.display = disp;
        snap.connected_peers[0].origin_x_mm = 1000.0;
        snap.connected_peers[0].origin_y_mm = 0.0;

        let mut asleep_mid = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("mid-asleep"),
                "Asleep Mid",
                Platform::Windows,
                DeviceRole::Control,
                disp,
                DeviceCapabilities::desktop_full(),
            ),
            "33".repeat(32),
            1000.0 + w_mm,
            0.0,
            true,
        );
        asleep_mid.screen_off = true;
        asleep_mid.connection_path = ConnectionPath::default();

        let mut wan_far = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("wan-far"),
                "WAN Far",
                Platform::MacOs,
                DeviceRole::Control,
                disp,
                DeviceCapabilities::desktop_full(),
            ),
            "44".repeat(32),
            1000.0 + w_mm * 2.0,
            0.0,
            false,
        );
        wan_far.reachable = true;
        wan_far.connection_path = ConnectionPath::DirectWan;

        snap.connected_peers.push(asleep_mid);
        snap.connected_peers.push(wan_far);
        snap.slide_screen_peers
            .extend(["mac-c".to_owned(), "mid-asleep".to_owned(), "wan-far".to_owned()]);

        assert!(
            has_chained_slide_neighbor(&snap, "mac-c", 0, Edge::Right, 0.5, &[]),
            "must bridge across asleep intermediate to WAN-reachable slide peer"
        );

        // Vertically offset neighbor (no direct Y-overlap at cursor_frac=0.95) still resolves via
        // `find_slide_edge_fallback`, preventing false P4 toggle-back when core routes to P3!
        snap.connected_peers.retain(|p| p.device.id.as_str() == "mac-c");
        let mut offset_peer = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("offset-peer"),
                "Offset Peer",
                Platform::MacOs,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1280, 720, 11.0, 2.0),
                DeviceCapabilities::desktop_full(),
            ),
            "55".repeat(32),
            1000.0 + w_mm,
            0.0,
            true,
        );
        offset_peer.connection_path = ConnectionPath::default();
        snap.connected_peers.push(offset_peer);
        snap.slide_screen_peers.push("offset-peer".to_owned());
        let _ = h_mm;
        assert!(
            has_chained_slide_neighbor(&snap, "mac-c", 0, Edge::Right, 0.95, &[]),
            "vertically offset chained peer on same outer edge must match via find_slide_edge_fallback"
        );

        // 4. Pushing the entry outer edge with no chained neighbor does NOT trigger toggle-back
        //    even when `return_edge_occupied = true` and `has_chained_parent = true`; the viewport
        //    remains active (user returns via the A-side exit return strip or Esc × 2).
        snap.connected_peers.retain(|p| p.device.id.as_str() == "mac-c");
        let mut app = SlideTestApp {
            snap,
            state: SlideViewportState::default(),
            commands: Vec::new(),
            last_actions: SlideViewportActions::default(),
            saw_handoff: false,
            saw_demote: false,
            saw_return: false,
        };
        let t_enter = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .expect("2s ago");
        let _ = app.state.begin_slide_in_with_hub_stream_ex(
            peer_c,
            Edge::Right,
            Edge::Right,
            0,
            true, // has_chained_parent!
            true,
            false,
            Rect::new(1280.0, 0.0, 1280.0, 720.0),
            1,
            t_enter,
        );
        app.state.phase = SlidePhase::Active;
        app.state.anim_t = 1.0;
        app.state.return_edge_armed = true;
        app.state.pending_edge_push = Some((
            Edge::Right,
            Instant::now()
                .checked_sub(RETURN_EDGE_DWELL + Duration::from_millis(20))
                .expect("dwell elapsed"),
        ));
        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(1280.0, 720.0, 1.0).unwrap();
        ctx.input.pointer = Some((1278.0, 360.0));
        ctx.frame(&mut surface, &mut app);
        assert_eq!(
            app.state.phase,
            SlidePhase::Active,
            "entry outer edge with no chained neighbor must stay active (no P4 toggle-back)"
        );
    }

    #[test]
    fn pre_first_frame_cpu_presentation_matches_steady_state_without_1px_bounce() {
        let mut st = SlideViewportState {
            monitor_bounds: Rect::new(0.0, 0.0, 2048.0, 1152.0),
            presentation: SlidePresentation::FullDisplay,
            ..SlideViewportState::default()
        };

        // Negotiated 2560x1654 Mac Retina stream on a 2560x1440 (2048x1152 @ 1.25x) Windows host:
        // using logical 1728x1117 previously yielded 2227x1440 before bouncing to 2228x1440 on
        // frame 1, tearing down `RgbaFramePool` + `GpuRgbaScaler`. Using accepted stream dims
        // hits 2228x1440 immediately from frame 0.
        let pre = st.compute_pre_first_frame_cpu_presentation(2560, 1654, 1.25);
        let (steady_w, steady_h) =
            crate::remote_viewer::compute_fitted_surface_size(2560, 1654, 2048.0, 1152.0, 1.25);
        let steady = crate::remote_viewer::compute_viewer_target_physical_size(
            steady_w, steady_h, None, 1.25,
        )
        .map(|(width, height)| unbezel_runtime::UspViewerPresentation::CpuScaled { width, height });

        assert_eq!(
            pre,
            Some(unbezel_runtime::UspViewerPresentation::CpuScaled {
                width: 2228,
                height: 1440,
            })
        );
        assert_eq!(pre, steady);

        // Phone drawer mode does not publish a full-display pre-first-frame presentation.
        st.presentation = SlidePresentation::PhoneDrawer;
        assert_eq!(
            st.compute_pre_first_frame_cpu_presentation(576, 1280, 1.25),
            None
        );
    }

    #[test]
    fn hud_capsule_blocks_only_capsule_bounds_not_adjacent_top_bar_clicks() {
        let win_w = 2048.0;
        // Centered 440px capsule at [804..1244, 12..58]
        let capsule = Some(Rect::new(804.0, HUD_CAPSULE_TOP, 440.0, HUD_CAPSULE_H));
        // Inside capsule: blocked so HUD buttons receive clicks cleanly.
        assert!(pointer_hits_hud_capsule(
            Some((1024.0, 32.0)),
            capsule,
            win_w
        ));
        assert!(pointer_hits_hud_capsule(
            Some((802.0, 32.0)),
            capsule,
            win_w
        ));
        // Outside capsule but still inside the old 960x80 hotzone (e.g. browser tab / window
        // titlebar to the left or right of the pill): must NOT be blocked!
        assert!(pointer_in_hud_hotzone(Some((640.0, 32.0)), win_w, true));
        assert!(!pointer_hits_hud_capsule(
            Some((640.0, 32.0)),
            capsule,
            win_w
        ));
        assert!(!pointer_hits_hud_capsule(
            Some((1400.0, 32.0)),
            capsule,
            win_w
        ));
        // Below capsule bottom + margin (still inside old max_y=80 hotzone): must NOT be blocked!
        assert!(pointer_in_hud_hotzone(Some((1024.0, 72.0)), win_w, true));
        assert!(!pointer_hits_hud_capsule(
            Some((1024.0, 72.0)),
            capsule,
            win_w
        ));
    }

    #[test]
    fn slide_viewport_auto_restarts_stream_after_connecting_workspace_path_upgrade() {
        let peer_id = "wan-mac-peer";
        let peer_target = UiTarget::Peer(peer_id.into());
        let mut snap = AppSnapshot::default();
        let peer = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new(peer_id),
                "Mac",
                Platform::MacOs,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(2560, 1654, 14.0, 2.0),
                DeviceCapabilities::desktop_full(),
            ),
            "aa".repeat(32),
            0.0,
            0.0,
            true,
        );
        snap.connected_peers.push(peer);
        let mut st = SlideViewportState::default();
        let now = Instant::now();
        let _ = st.begin_slide_in_with_hub_stream_ex(
            peer_target.clone(),
            Edge::Top,
            Edge::Top,
            0,
            false,
            false,
            true,
            Rect::new(0.0, 0.0, 1280.0, 720.0),
            0,
            now,
        );
        st.viewer.transition_phase = RemoteTransitionPhase::ConnectingWorkspace;
        st.phase = SlidePhase::Active;
        st.anim_t = 1.0;

        // Path upgrade arrives before frame 0 while ConnectingWorkspace is active.
        let prewarm_req = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        st.on_usp_stopped(
            prewarm_req,
            Some(2817),
            &peer_target,
            Some(unbezel_runtime::hub::USP_PATH_UPGRADED.to_owned()),
            true,
        );
        assert_eq!(st.viewer.transition_phase, RemoteTransitionPhase::None);
        assert!(st.viewer.auto_stream_pending);

        let mut app = SlideTestApp {
            snap,
            state: st,
            commands: Vec::new(),
            last_actions: SlideViewportActions::default(),
            saw_handoff: false,
            saw_demote: false,
            saw_return: false,
        };
        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(1280.0, 720.0, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);
        assert!(
            app.commands.iter().any(|c| matches!(
                c,
                UiCommand::StartUspStream {
                    target: UiTarget::Peer(id),
                    ..
                } if id == peer_id
            )),
            "slide viewport must immediately re-offer StartUspStream after pre-first-frame path upgrade: {:?}",
            app.commands
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn multi_monitor_prewarm_reuses_nonzero_display_stream_without_killing_or_poisoning() {
        let bounds = Rect::new(0.0, 0.0, 1512.0, 982.0);
        let now = Instant::now();

        // Case A: Prewarm for display 1 already accepted (Streaming) before SlideFocusEntered.
        let peer_a_id = "multi-mon-prewarm-established";
        let peer_a = UiTarget::Peer(peer_a_id.into());
        let mut st_a = SlideViewportState::default();
        let req_a = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        unbezel_runtime::hub::record_usp_prewarm_request(peer_a_id, req_a, 1);

        let prewarm_cmds = st_a.attach_hub_prewarm(peer_a.clone(), Edge::Left, bounds, 0);
        assert!(prewarm_cmds.is_empty());
        assert_eq!(st_a.viewer.display_index, 1);
        st_a.on_usp_started(req_a, 2547, &peer_a, UspStreamMode::HybridAdaptive);
        assert_eq!(st_a.viewer.stream_status, UspStreamStatus::Streaming);
        assert_eq!(st_a.viewer.active_stream_session_id, Some(2547));

        let enter_cmds = st_a.begin_slide_in_with_hub_stream_ex(
            peer_a.clone(),
            Edge::Left,
            Edge::Left,
            1,
            false,
            false,
            false,
            bounds,
            0,
            now,
        );
        assert!(
            !enter_cmds
                .iter()
                .any(|c| matches!(c, UiCommand::StopUspStream { .. })),
            "reusing hub pre-warm for display 1 must NOT send StopUspStream: {enter_cmds:?}"
        );
        assert_eq!(st_a.viewer.display_index, 1);
        assert_eq!(st_a.viewer.stream_status, UspStreamStatus::Streaming);
        assert_eq!(st_a.viewer.active_stream_session_id, Some(2547));
        assert_eq!(st_a.viewer.active_stream_request_id, req_a);

        // Case B: Prewarm for display 1 still in-flight (Starting) when SlideFocusEntered arrives.
        let peer_b_id = "multi-mon-prewarm-inflight";
        let peer_b = UiTarget::Peer(peer_b_id.into());
        let mut st_b = SlideViewportState::default();
        let req_b = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        unbezel_runtime::hub::record_usp_prewarm_request(peer_b_id, req_b, 1);

        let _ = st_b.attach_hub_prewarm(peer_b.clone(), Edge::Left, bounds, 0);
        assert_eq!(st_b.viewer.display_index, 1);
        assert_eq!(st_b.viewer.stream_status, UspStreamStatus::Starting);
        assert_eq!(st_b.viewer.active_stream_request_id, req_b);

        let enter_cmds_b = st_b.begin_slide_in_with_hub_stream_ex(
            peer_b.clone(),
            Edge::Left,
            Edge::Left,
            1,
            false,
            false,
            false,
            bounds,
            0,
            now,
        );
        assert!(enter_cmds_b.is_empty());
        assert_eq!(st_b.viewer.display_index, 1);
        assert_eq!(st_b.viewer.active_stream_request_id, req_b);
        assert_eq!(st_b.viewer.last_finished_hub_prewarm_request_id, 0);

        // Subsequent UspStreamStarted for `req_b` MUST be accepted (never stuck on Starting!).
        st_b.on_usp_started(req_b, 2548, &peer_b, UspStreamMode::HybridAdaptive);
        assert_eq!(st_b.viewer.stream_status, UspStreamStatus::Streaming);
        assert_eq!(st_b.viewer.active_stream_session_id, Some(2548));

        // Case C: Hub genuinely superseded pre-warm (R0 on display 0 -> R1 on display 1) before
        // SlideFocusEntered: UI tears down R0 and binds cleanly to R1.
        let peer_c_id = "multi-mon-prewarm-superseded";
        let peer_c = UiTarget::Peer(peer_c_id.into());
        let mut st_c = SlideViewportState::default();
        let req_c0 = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        unbezel_runtime::hub::record_usp_prewarm_request(peer_c_id, req_c0, 0);
        let _ = st_c.attach_hub_prewarm(peer_c.clone(), Edge::Bottom, bounds, 0);
        st_c.on_usp_started(req_c0, 2600, &peer_c, UspStreamMode::HybridAdaptive);

        let req_c1 = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        unbezel_runtime::hub::record_usp_prewarm_request(peer_c_id, req_c1, 1);
        let enter_cmds_c = st_c.begin_slide_in_with_hub_stream_ex(
            peer_c.clone(),
            Edge::Bottom,
            Edge::Bottom,
            1,
            false,
            false,
            false,
            bounds,
            0,
            now,
        );
        assert!(
            enter_cmds_c.iter().any(|c| matches!(
                c,
                UiCommand::StopUspStream {
                    session_id: Some(2600)
                }
            )),
            "superseded pre-warm session 2600 must be stopped: {enter_cmds_c:?}"
        );
        assert_eq!(st_c.viewer.display_index, 1);
        assert_eq!(st_c.viewer.active_stream_request_id, req_c1);
        assert_eq!(st_c.viewer.last_finished_hub_prewarm_request_id, req_c0);
        st_c.on_usp_started(req_c1, 2601, &peer_c, UspStreamMode::HybridAdaptive);
        assert_eq!(st_c.viewer.stream_status, UspStreamStatus::Streaming);
        assert_eq!(st_c.viewer.active_stream_session_id, Some(2601));

        let _ = st_a.viewer.stop_stream();
        let _ = st_b.viewer.stop_stream();
        let _ = st_c.viewer.stop_stream();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn disconnected_remote_monitor_top_edge_does_not_return_to_mac_but_connected_monitor_does() {
        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, MonitorRect,
            Platform,
        };
        use unbezel_transport::ConnectionPath;

        let mac_display = DisplaySpec {
            pixel_width: 1512,
            pixel_height: 982,
            physical_width_mm: 344.24,
            physical_height_mm: 222.52,
            scale_factor: 2.0,
        };
        let win_display = DisplaySpec {
            pixel_width: 5120,
            pixel_height: 1440,
            physical_width_mm: 1194.0,
            physical_height_mm: 336.0,
            scale_factor: 1.0,
        };
        let win_monitors = vec![
            MonitorRect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
            MonitorRect {
                x: 2560,
                y: 0,
                width: 2560,
                height: 1440,
            },
        ];

        let mut win_peer = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("qianding"),
                "Qianding",
                Platform::Windows,
                DeviceRole::Control,
                win_display,
                DeviceCapabilities::desktop_full(),
            ),
            "fp-qianding",
            0.0,
            mac_display.physical_height_mm,
            true,
        );
        win_peer.monitors = win_monitors;
        win_peer.connection_path = ConnectionPath::default();

        let snap = AppSnapshot {
            local_device: Some(DeviceInfo::new(
                DeviceId::new("mac-local"),
                "Mac",
                Platform::MacOs,
                DeviceRole::Control,
                mac_display,
                DeviceCapabilities::desktop_full(),
            )),
            connected_peers: vec![win_peer],
            slide_screen_peers: vec!["fp-qianding".to_owned()],
            ..AppSnapshot::default()
        };

        let t0 = Instant::now();
        let mut st = SlideViewportState::default();
        let _ = st.begin_slide_in_with_hub_stream_ex(
            UiTarget::Peer("qianding".into()),
            Edge::Bottom,
            Edge::Bottom,
            0,
            false,
            false,
            false,
            Rect::new(0.0, 0.0, 1512.0, 982.0),
            0,
            t0,
        );
        st.phase = SlidePhase::Active;
        st.anim_t = 1.0;

        // Arm outer edges past settle grace, then switch to right screen (display_index = 1).
        let t_armed = t0 + POST_ENTRY_OUTER_EDGE_GRACE + Duration::from_millis(50);
        let _ = st.update_slide_edge_crossing(t_armed, Some((756.0, 491.0)), 1512.0, 982.0, &snap);
        assert!(st.return_edge_armed);

        st.viewer.display_index = 1;
        let (a_m1_0, w_m1_0) = st.update_slide_edge_crossing(
            t_armed + Duration::from_millis(20),
            Some((756.0, 1.0)),
            1512.0,
            982.0,
            &snap,
        );
        assert_eq!((a_m1_0, w_m1_0), (None, None));
        assert_eq!(st.pending_edge_kind, None);
        let (a_m1_1, w_m1_1) = st.update_slide_edge_crossing(
            t_armed + Duration::from_millis(400),
            Some((756.0, 1.0)),
            1512.0,
            982.0,
            &snap,
        );
        assert_eq!((a_m1_1, w_m1_1), (None, None));
        assert_eq!(st.pending_edge_kind, None);

        // Switching back to left screen (display_index = 0, directly below Mac) allows Top return!
        st.viewer.display_index = 0;
        let t_m0 = t_armed + Duration::from_millis(500);
        let (a_m0_0, w_m0_0) =
            st.update_slide_edge_crossing(t_m0, Some((756.0, 1.0)), 1512.0, 982.0, &snap);
        assert_eq!(a_m0_0, None);
        assert!(w_m0_0.is_some());
        assert_eq!(
            st.pending_edge_kind,
            Some(PendingSlideEdgeKind::NormalReturn)
        );
        let (a_m0_1, _) = st.update_slide_edge_crossing(
            t_m0 + RETURN_EDGE_DWELL + Duration::from_millis(10),
            Some((756.0, 1.0)),
            1512.0,
            982.0,
            &snap,
        );
        assert!(matches!(
            a_m0_1,
            Some(SlideEdgeAction::CrossOuterEdge {
                push_edge: Edge::Top,
                is_return: true,
                ..
            })
        ));
    }

    #[test]
    fn unsupported_peer_terminal_stop_never_leaves_slide_viewport_stuck_connecting() {
        let bounds = Rect::new(0.0, 0.0, 1440.0, 900.0);
        let now = Instant::now();

        // Order 1 (normal Hub FIFO order): EdgeApproach (no pre-warm) -> SlideFocusEntered -> UspStreamStopped.
        let p1_id = "unsupported-peer-fifo";
        let p1 = UiTarget::Peer(p1_id.into());
        let mut st1 = SlideViewportState::default();
        let _ = st1.attach_hub_prewarm(p1.clone(), Edge::Right, bounds, 0);
        assert_eq!(st1.viewer.stream_status, UspStreamStatus::Starting);
        let _ = st1.begin_slide_in_with_hub_stream_ex(
            p1.clone(),
            Edge::Right,
            Edge::Right,
            0,
            false,
            false,
            false,
            bounds,
            0,
            now,
        );
        let req1 = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        unbezel_runtime::hub::record_usp_prewarm_request(p1_id, req1, 0);
        st1.on_usp_stopped(
            req1,
            None,
            &p1,
            Some("platform_unsupported: peer does not support USP".into()),
            true,
        );
        assert_eq!(st1.viewer.stream_status, UspStreamStatus::Idle);
        assert!(
            st1.viewer
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("platform_unsupported"))
        );

        // Order 2 (defense-in-depth): UspStreamStopped arrives BEFORE SlideFocusEntered.
        let p2_id = "unsupported-peer-early-stop";
        let p2 = UiTarget::Peer(p2_id.into());
        let mut st2 = SlideViewportState::default();
        let _ = st2.attach_hub_prewarm(p2.clone(), Edge::Right, bounds, 0);
        let req2 = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        unbezel_runtime::hub::record_usp_prewarm_request(p2_id, req2, 1);
        st2.on_usp_stopped(
            req2,
            None,
            &p2,
            Some("platform_unsupported: peer does not support USP".into()),
            true,
        );
        assert_eq!(st2.viewer.stream_status, UspStreamStatus::Idle);
        let _ = st2.begin_slide_in_with_hub_stream_ex(
            p2.clone(),
            Edge::Right,
            Edge::Right,
            1,
            false,
            false,
            false,
            bounds,
            0,
            now,
        );
        assert_eq!(
            st2.viewer.stream_status,
            UspStreamStatus::Idle,
            "terminal error for current entry attempt must NOT be overwritten with Starting"
        );
        assert!(
            st2.viewer
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("platform_unsupported"))
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn authoritative_slide_stack_handles_chained_handoff_parent_eviction_and_solid_wall_chain() {
        use unbezel_proto::{
            DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, MonitorRect,
            Platform,
        };
        use unbezel_transport::ConnectionPath;

        // Local Mac at [0..344.24mm], PeerA at [700..1100mm] above Win Monitor 1, and dual-monitor
        // Win below at [0..1194mm] (Monitor 0: [0..597mm], Monitor 1: [597..1194mm]).
        let mac_display = DisplaySpec {
            pixel_width: 1512,
            pixel_height: 982,
            physical_width_mm: 344.24,
            physical_height_mm: 222.52,
            scale_factor: 2.0,
        };
        let peer_a_display = DisplaySpec {
            pixel_width: 1920,
            pixel_height: 1080,
            physical_width_mm: 400.0,
            physical_height_mm: 222.52,
            scale_factor: 1.0,
        };
        let win_display = DisplaySpec {
            pixel_width: 5120,
            pixel_height: 1440,
            physical_width_mm: 1194.0,
            physical_height_mm: 336.0,
            scale_factor: 1.0,
        };
        let mut peer_a = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("peer-a"),
                "PeerA",
                Platform::MacOs,
                DeviceRole::Control,
                peer_a_display,
                DeviceCapabilities::desktop_full(),
            ),
            "fp-peer-a",
            700.0,
            0.0,
            true,
        );
        peer_a.connection_path = ConnectionPath::default();
        let mut win_peer = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("win-b"),
                "WinB",
                Platform::Windows,
                DeviceRole::Control,
                win_display,
                DeviceCapabilities::desktop_full(),
            ),
            "fp-win-b",
            0.0,
            mac_display.physical_height_mm,
            true,
        );
        win_peer.monitors = vec![
            MonitorRect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
            MonitorRect {
                x: 2560,
                y: 0,
                width: 2560,
                height: 1440,
            },
        ];
        win_peer.connection_path = ConnectionPath::default();

        // Extra peer sitting above Win Monitor 0 [360..560mm]: must NOT chain when pushing Top on
        // Win Monitor 1!
        let mut peer_above_m0 = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("peer-m0"),
                "PeerM0",
                Platform::MacOs,
                DeviceRole::Control,
                DisplaySpec {
                    pixel_width: 1280,
                    pixel_height: 800,
                    physical_width_mm: 200.0,
                    physical_height_mm: 140.0,
                    scale_factor: 1.0,
                },
                DeviceCapabilities::desktop_full(),
            ),
            "fp-peer-m0",
            360.0,
            mac_display.physical_height_mm - 140.0,
            true,
        );
        peer_above_m0.connection_path = ConnectionPath::default();

        let mut snap = AppSnapshot {
            local_device: Some(DeviceInfo::new(
                DeviceId::new("mac-local"),
                "Mac",
                Platform::MacOs,
                DeviceRole::Control,
                mac_display,
                DeviceCapabilities::desktop_full(),
            )),
            connected_peers: vec![peer_a, win_peer, peer_above_m0],
            slide_screen_peers: vec![
                "fp-peer-a".to_owned(),
                "fp-win-b".to_owned(),
                "fp-peer-m0".to_owned(),
            ],
            ..AppSnapshot::default()
        };

        // 1. Chained viewer handoff (`PeerA -> WinB`): `dst_vp.target` was ALREADY overwritten to
        //    `WinB` before `begin_slide_in_with_hub_stream_ex` ran, while engine's authoritative
        //    `snap.slide_stacks[0]` is `["peer-a", "win-b"]`.
        snap.slide_stacks
            .insert(0, vec!["peer-a".to_owned(), "win-b".to_owned()]);
        let t0 = Instant::now();
        let mut st = SlideViewportState {
            target: Some(UiTarget::Peer("win-b".into())),
            ..SlideViewportState::default()
        };
        let _ = st.begin_slide_in_with_hub_stream_ex(
            UiTarget::Peer("win-b".into()),
            Edge::Bottom,
            Edge::Bottom,
            1,
            true,
            false,
            false,
            Rect::new(0.0, 0.0, 1512.0, 982.0),
            0,
            t0,
        );
        st.sync_authoritative_slide_stack(&snap);
        assert_eq!(st.chained_parents, vec!["peer-a".to_owned()]);
        assert!(st.has_chained_parent);
        st.phase = SlidePhase::Active;
        st.anim_t = 1.0;

        let t_armed = t0 + POST_ENTRY_OUTER_EDGE_GRACE + Duration::from_millis(50);
        let _ = st.update_slide_edge_crossing(t_armed, Some((756.0, 491.0)), 1512.0, 982.0, &snap);

        // On WinB Monitor 1 (directly below PeerA!), Top MUST return to PeerA (NormalReturn).
        let _ = st.update_slide_edge_crossing(
            t_armed + Duration::from_millis(10),
            Some((756.0, 1.0)),
            1512.0,
            982.0,
            &snap,
        );
        assert_eq!(
            st.pending_edge_kind,
            Some(PendingSlideEdgeKind::NormalReturn)
        );

        // 2. Non-top parent PeerA is evicted from the stack while still connected (e.g. mounted on
        //    a sibling monitor): authoritative stack shrinks to `["win-b"]`, so Top on Monitor 1
        //    switches from NormalReturn (to parent PeerA) to ChainPeer (`is_return: false`).
        snap.slide_stacks.insert(0, vec!["win-b".to_owned()]);
        st.sync_authoritative_slide_stack(&snap);
        assert!(st.chained_parents.is_empty());
        assert!(!st.has_chained_parent);
        st.pending_edge_push = None;
        let _ = st.update_slide_edge_crossing(
            t_armed + Duration::from_millis(200),
            Some((756.0, 1.0)),
            1512.0,
            982.0,
            &snap,
        );
        assert_eq!(st.pending_edge_kind, Some(PendingSlideEdgeKind::ChainPeer));

        // 3. Once PeerA disconnects, WinB Monitor 1 neither connects to Local Mac NOR borrows
        //    `peer-m0` (sitting above Monitor 0 only) via fallback -> Top becomes a solid wall!
        snap.connected_peers[0].connected = false;
        snap.connected_peers[0].reachable = false;
        let (a_wall, w_wall) = st.update_slide_edge_crossing(
            t_armed + Duration::from_millis(500),
            Some((756.0, 1.0)),
            1512.0,
            982.0,
            &snap,
        );
        assert_eq!((a_wall, w_wall), (None, None));
        assert_eq!(st.pending_edge_kind, None);
    }

    #[test]
    fn mac_elevation_retries_are_throttled_bounded_and_reset_cleanly() {
        let mut st = SlideViewportState::default();
        let t0 = Instant::now();

        // First attempt runs immediately (pre-reveal frame 0).
        assert!(st.should_attempt_mac_elevation(t0));
        st.record_mac_elevation_result(false, t0);
        assert!(!st.mac_elevated);
        assert_eq!(st.mac_elevate_attempts, 1);

        // Throttled inside retry interval; repaint delay reports remaining wait.
        let t_mid = t0 + Duration::from_millis(20);
        assert!(!st.should_attempt_mac_elevation(t_mid));
        assert_eq!(
            st.mac_elevation_retry_delay(t_mid),
            Some(MAC_ELEVATE_RETRY_INTERVAL.saturating_sub(Duration::from_millis(20)))
        );

        // Retries once interval elapses and stops permanently after success.
        let t_next = t0 + MAC_ELEVATE_RETRY_INTERVAL;
        assert!(st.should_attempt_mac_elevation(t_next));
        st.record_mac_elevation_result(true, t_next);
        assert!(st.mac_elevated);
        assert!(!st.should_attempt_mac_elevation(t_next + Duration::from_secs(1)));
        assert_eq!(st.mac_elevation_retry_delay(t_next), None);

        // Reset restores full bounded retry budget and exhausts cleanly after MAX_ATTEMPTS.
        st.reset_mac_elevation();
        assert!(!st.mac_elevated);
        assert_eq!(st.mac_elevate_attempts, 0);
        let mut t = t_next + Duration::from_secs(2);
        for _ in 0..MAC_ELEVATE_MAX_ATTEMPTS {
            assert!(st.should_attempt_mac_elevation(t));
            st.record_mac_elevation_result(false, t);
            t += MAC_ELEVATE_RETRY_INTERVAL;
        }
        assert!(!st.should_attempt_mac_elevation(t + Duration::from_secs(5)));
        assert_eq!(st.mac_elevation_retry_delay(t), None);
    }

    #[test]
    fn skipped_prewarm_stop_only_promotes_matching_active_viewport() {
        let peer_a = UiTarget::Peer("peer-active-a".to_owned());
        let peer_b = UiTarget::Peer("peer-asleep-b".to_owned());
        let bounds = Rect::new(0.0, 0.0, 1512.0, 982.0);
        let now = Instant::now();
        let alloc_req = |peer_id: &str| {
            let id = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
            unbezel_runtime::hub::record_usp_prewarm_request(peer_id, id, 0);
            id
        };

        let mut vp_a = SlideViewportState::default();
        let req_a = alloc_req("peer-active-a");
        let _ = vp_a.begin_slide_in_with_hub_stream(peer_a.clone(), Edge::Right, bounds, 0, now);
        vp_a.phase = SlidePhase::Active;
        vp_a.on_usp_started(req_a, 101, &peer_a, UspStreamMode::HybridAdaptive);
        assert_eq!(vp_a.viewer.active_stream_session_id, Some(101));
        assert!(vp_a.viewer.is_usp_active());

        // 1. Broadcast stop for unrelated peer B MUST NOT reset active viewport A.
        let req_b = alloc_req("peer-asleep-b");
        vp_a.on_usp_stopped(
            req_b,
            Some(202),
            &peer_b,
            Some(unbezel_runtime::hub::USP_PREWARM_SKIPPED_DISPLAY_ASLEEP.to_owned()),
            false,
        );
        assert_eq!(vp_a.viewer.active_stream_session_id, Some(101));
        assert!(vp_a.viewer.is_usp_active());
        assert_eq!(vp_a.viewer.active_stream_request_id, req_a);

        // 2. Stale session/request stop for peer A MUST NOT reset viewport A's live session 101.
        vp_a.on_usp_stopped(
            req_a,
            Some(99),
            &peer_a,
            Some(unbezel_runtime::hub::USP_PREWARM_SKIPPED_DISPLAY_ASLEEP.to_owned()),
            false,
        );
        assert_eq!(vp_a.viewer.active_stream_session_id, Some(101));
        assert!(vp_a.viewer.is_usp_active());

        // 3. Matching stop while SlidingOut MUST NOT re-attach to a promoted stream.
        vp_a.phase = SlidePhase::SlidingOut;
        vp_a.on_usp_stopped(
            req_a,
            Some(101),
            &peer_a,
            Some(unbezel_runtime::hub::USP_PREWARM_SKIPPED_DISPLAY_ASLEEP.to_owned()),
            false,
        );
        assert!(!vp_a.viewer.is_usp_active());

        // 4. Matching stop while Active adopts the promoted deliberate hub request cleanly.
        let req_b2 = alloc_req("peer-asleep-b");
        let mut vp_b = SlideViewportState::default();
        let _ = vp_b.begin_slide_in_with_hub_stream(peer_b.clone(), Edge::Right, bounds, 0, now);
        vp_b.phase = SlidePhase::Active;
        let req_b3 = alloc_req("peer-asleep-b");
        vp_b.on_usp_stopped(
            req_b2,
            Some(203),
            &peer_b,
            Some(unbezel_runtime::hub::USP_PREWARM_SKIPPED_DISPLAY_ASLEEP.to_owned()),
            false,
        );
        assert!(vp_b.viewer.is_usp_active());
        assert_eq!(vp_b.viewer.active_stream_request_id, req_b3);
    }
}
