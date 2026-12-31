//! Non-focusing floating SMS OTP HUD anchored once near the local pointer.
//!
//! Design goals:
//! - Appears once beside the active cursor (offset above-right, flipping if near an edge)
//!   and stays stationary so it never blocks typing or runs away when clicking "Copy" / "Close".
//! - When keyboard/mouse focus is on a remote device (so the local OS cursor is parked/hidden
//!   at an anchor), falls back cleanly to the primary display's top-right work area.
//! - Keeps OTP digits strictly in volatile memory for the HUD lifetime and clears them on close.

use std::time::{Duration, Instant};

use cpui::{Color, CursorIcon, Font, IconName, Options, Painter, Rect, Sizing, Ui, Window};
use unbezel_proto::DisplaySpec;

use crate::backend::{OtpHudEvent, SecretOtp, UiCommand};
use crate::state::AppSnapshot;
use crate::{brand_ink, brand_wash, truncate_to_width};

const CARD_W: f32 = 320.0;
const CARD_H: f32 = 60.0;
const SHADOW_PAD: f32 = 12.0;
const HUD_WIN_W: f32 = CARD_W + SHADOW_PAD * 2.0;
const HUD_WIN_H: f32 = CARD_H + SHADOW_PAD * 2.0;
/// Vertical clearance reserved below an active top-right OTP HUD (`CARD_H + 12px gap`)
/// so the cross-device notification HUD stacks cleanly beneath it with zero overlap.
pub(crate) const TOP_RIGHT_CLEARANCE_Y: f32 = CARD_H + 12.0;

const CURSOR_OFFSET_X: f32 = 18.0;
const CURSOR_OFFSET_Y: f32 = 18.0;
const CURSOR_FLIP_BELOW_Y: f32 = 22.0;
const EDGE_MARGIN: f32 = 12.0;
const FALLBACK_TOP_RIGHT_MARGIN: f32 = 16.0;

const ENTER_ANIM_SECS: f32 = 0.16;
const EXIT_ANIM_SECS: f32 = 0.18;
const AUTO_COPIED_TTL: Duration = Duration::from_millis(4_500);
const MANUAL_COPY_TTL: Duration = Duration::from_millis(8_000);
const POST_MANUAL_COPY_TTL: Duration = Duration::from_millis(1_200);

pub(crate) fn otp_hud_window() -> Window {
    Window::named("unbezel_otp_hud")
}

/// Monitor geometry used for deterministic multi-screen HUD placement and unit tests.
#[derive(Debug, Clone, Copy)]
struct MonitorRects {
    bounds: Rect,
    work_area: Rect,
}

#[derive(Clone)]
pub(crate) struct ActiveOtpHud {
    pub(crate) offer_id: u64,
    pub(crate) source_name: String,
    code: String,
    pub(crate) materialized: bool,
    pub(crate) manually_copied_at: Option<Instant>,
    pub(crate) shown_at: Instant,
    pub(crate) last_tick_at: Instant,
    pub(crate) active_elapsed: Duration,
    pub(crate) ttl: Duration,
    pub(crate) exit_started_at: Option<Instant>,
    pub(crate) needs_placement: bool,
    pub(crate) pointer_hint: Option<(f32, f32)>,
    pub(crate) anchored_top_right: bool,
}

impl std::fmt::Debug for ActiveOtpHud {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveOtpHud")
            .field("offer_id", &self.offer_id)
            .field("source_name", &self.source_name)
            .field("code", &"[REDACTED]")
            .field("materialized", &self.materialized)
            .field("needs_placement", &self.needs_placement)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
pub(crate) struct OtpHudState {
    pub(crate) active: Option<ActiveOtpHud>,
}

impl OtpHudState {
    pub(crate) fn show(&mut self, event: OtpHudEvent, pointer_hint: Option<(f32, f32)>) {
        self.clear();
        let now = Instant::now();
        let ttl = if event.materialized {
            AUTO_COPIED_TTL
        } else {
            MANUAL_COPY_TTL
        };
        self.active = Some(ActiveOtpHud {
            offer_id: event.offer_id,
            source_name: event.source_name,
            code: event.code.0,
            materialized: event.materialized,
            manually_copied_at: None,
            shown_at: now,
            last_tick_at: now,
            active_elapsed: Duration::ZERO,
            ttl,
            exit_started_at: None,
            needs_placement: true,
            pointer_hint,
            anchored_top_right: pointer_hint.is_none(),
        });
    }

    /// Returns `true` when an active OTP HUD occupies the primary monitor's top-right zone
    /// so the cross-device notification HUD offsets cleanly underneath it.
    pub(crate) fn occupies_primary_top_right(&self, snap: &AppSnapshot) -> bool {
        let Some(active) = self.active.as_ref() else {
            return false;
        };
        active.anchored_top_right || (active.needs_placement && !local_device_holds_focus(snap))
    }

    /// Clears all HUD state and wipes the in-memory OTP string immediately.
    pub(crate) fn clear(&mut self) {
        if let Some(mut active) = self.active.take() {
            active.code.clear();
        }
    }
}

/// Formats an OTP for quick eye scanning (`482910` -> `482 910`, `48291035` -> `4829 1035`)
/// while preserving 4-digit and alphanumeric codes unbroken so users never misread spaces.
pub(crate) fn format_otp_display(code: &str) -> String {
    let trimmed = code.trim();
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        match trimmed.len() {
            6 => return format!("{} {}", &trimmed[..3], &trimmed[3..]),
            8 => return format!("{} {}", &trimmed[..4], &trimmed[4..]),
            _ => {}
        }
    }
    trimmed.to_owned()
}

/// Masked representation shown when `otp_hud_hide_digits` is enabled and the pointer is not hovering.
pub(crate) fn format_otp_masked(code: &str) -> String {
    let len = code.trim().chars().count();
    match len {
        6 => "••• •••".to_owned(),
        8 => "•••• ••••".to_owned(),
        _ => "•".repeat(len.clamp(4, 8)),
    }
}

fn logical_fallback_area(display: Option<DisplaySpec>) -> Rect {
    let Some(d) = display else {
        return Rect::new(0.0, 28.0, 1440.0, 820.0);
    };
    #[cfg(target_os = "macos")]
    let (sw, sh) = (
        d.pixel_width.max(640) as f32,
        d.pixel_height.max(480) as f32,
    );
    #[cfg(not(target_os = "macos"))]
    let (sw, sh) = {
        let scale = d.scale_factor.max(1.0);
        (
            (d.pixel_width.max(640) as f32 / scale).max(640.0),
            (d.pixel_height.max(480) as f32 / scale).max(480.0),
        )
    };
    let top = if cfg!(target_os = "macos") { 28.0 } else { 0.0 };
    let bottom = if cfg!(target_os = "macos") { 52.0 } else { 44.0 };
    Rect::new(0.0, top, sw, (sh - top - bottom).max(200.0))
}

/// Computes the transparent OS window origin `(x, y)` once per OTP arrival.
///
/// - When the local device holds keyboard/mouse focus and a pointer coordinate is available,
///   places the card offset above-right of the pointer (flipping left/below if near an edge)
///   clamped inside the containing monitor's work area.
/// - Otherwise (e.g. local cursor is hidden/parked because focus is on a remote device),
///   places the card cleanly in the primary monitor's top-right work area.
fn resolve_hud_window_origin(
    pointer: Option<(f32, f32)>,
    local_has_focus: bool,
    monitors: &[MonitorRects],
    fallback_display: Option<DisplaySpec>,
) -> (f32, f32) {
    let fallback_area = monitors
        .first()
        .map_or_else(|| logical_fallback_area(fallback_display), |m| m.work_area);

    let (card_x, card_y) = if local_has_focus && let Some((px, py)) = pointer {
        let area = monitors
            .iter()
            .find(|m| m.bounds.contains(px, py))
            .map_or(fallback_area, |m| m.work_area);
        let min_x = area.x + EDGE_MARGIN;
        let max_x = (area.x + area.w - CARD_W - EDGE_MARGIN).max(min_x);
        let min_y = area.y + EDGE_MARGIN;
        let max_y = (area.y + area.h - CARD_H - EDGE_MARGIN).max(min_y);

        let right_candidate = px + CURSOR_OFFSET_X;
        let raw_x = if right_candidate + CARD_W <= area.x + area.w - EDGE_MARGIN {
            right_candidate
        } else {
            px - CARD_W - CURSOR_OFFSET_X
        };
        let above_candidate = py - CARD_H - CURSOR_OFFSET_Y;
        let raw_y = if above_candidate >= min_y {
            above_candidate
        } else {
            py + CURSOR_FLIP_BELOW_Y
        };
        (raw_x.clamp(min_x, max_x), raw_y.clamp(min_y, max_y))
    } else {
        let min_x = fallback_area.x + EDGE_MARGIN;
        let card_x =
            (fallback_area.x + fallback_area.w - CARD_W - FALLBACK_TOP_RIGHT_MARGIN).max(min_x);
        let card_y = fallback_area.y + FALLBACK_TOP_RIGHT_MARGIN;
        (card_x, card_y)
    };

    (card_x - SHADOW_PAD, card_y - SHADOW_PAD)
}

pub(crate) fn current_local_pointer_hint() -> Option<(f32, f32)> {
    #[cfg(target_os = "macos")]
    {
        unbezel_platform::mac::global_pointer_position()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

fn query_ui_pointer(ui: &Ui<'_>) -> Option<(f32, f32)> {
    #[cfg(windows)]
    {
        let (index, x, y) = unbezel_platform::win::pointer_on_monitor()?;
        let monitor = ui.monitors().get(index)?;
        Some((
            monitor.bounds.x + x / monitor.scale.max(1.0),
            monitor.bounds.y + y / monitor.scale.max(1.0),
        ))
    }
    #[cfg(not(windows))]
    {
        let _ = ui;
        #[cfg(target_os = "macos")]
        {
            unbezel_platform::mac::global_pointer_position()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }
}

pub(crate) fn local_device_holds_focus(snap: &AppSnapshot) -> bool {
    let local_id = snap.local_id();
    snap.active_focus.is_empty() || local_id.is_empty() || snap.active_focus == local_id
}

pub(crate) fn otp_hud_window_options(
    snap: &AppSnapshot,
    pointer_hint: Option<(f32, f32)>,
) -> Options {
    let display = snap.local_device.as_ref().map(|d| d.display);
    let (x, y) = resolve_hud_window_origin(
        pointer_hint,
        local_device_holds_focus(snap),
        &[],
        display,
    );
    crate::desktop_window("Unbezel 验证码")
        .size(HUD_WIN_W, HUD_WIN_H)
        .position(x, y)
        .always_on_top(true)
        .decorations(false)
        .transparent(true)
        .resizable(false)
        .focused(false)
        .skip_taskbar(true)
}

fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

fn card_rect(win_w: f32, win_h: f32, y_offset: f32) -> Rect {
    let x = ((win_w - CARD_W) * 0.5).max(0.0);
    let y = ((win_h - CARD_H) * 0.5 + y_offset).max(0.0);
    Rect::new(x, y, CARD_W.min(win_w), CARD_H.min(win_h))
}

fn close_button_rect(card: Rect) -> Rect {
    Rect::new(card.x + card.w - 32.0, card.y + (card.h - 24.0) * 0.5, 24.0, 24.0)
}

fn action_button_rect(card: Rect, materialized: bool) -> Rect {
    let w = if materialized { 66.0 } else { 58.0 };
    let h = 26.0;
    Rect::new(
        card.x + card.w - 32.0 - 6.0 - w,
        card.y + (card.h - h) * 0.5,
        w,
        h,
    )
}

struct HudPaintFrame<'a> {
    card: Rect,
    action_rect: Rect,
    close_rect: Rect,
    display_code: &'a str,
    subtitle: &'a str,
    materialized: bool,
    just_manually_copied: bool,
    masked: bool,
    hovering_card: bool,
    hovering_action: bool,
    hovering_close: bool,
    alpha: f32,
    remaining_fraction: f32,
}

fn apply_pending_placement(ui: &mut Ui<'_>, snap: &AppSnapshot, active: &mut ActiveOtpHud) {
    if !active.needs_placement {
        return;
    }
    let monitors: Vec<MonitorRects> = ui
        .monitors()
        .iter()
        .map(|m| MonitorRects {
            bounds: m.bounds,
            work_area: m.work_area,
        })
        .collect();
    let display = snap.local_device.as_ref().map(|d| d.display);
    let pointer = query_ui_pointer(ui).or(active.pointer_hint);
    let local_focus = local_device_holds_focus(snap);
    let (x, y) = resolve_hud_window_origin(pointer, local_focus, &monitors, display);
    let primary_area = monitors
        .first()
        .map_or_else(|| logical_fallback_area(display), |m| m.work_area);
    let card_x = x + SHADOW_PAD;
    let card_y = y + SHADOW_PAD;
    let overlaps_top_right_lane = card_x + CARD_W > primary_area.x + primary_area.w - 400.0
        && card_y < primary_area.y + FALLBACK_TOP_RIGHT_MARGIN + TOP_RIGHT_CLEARANCE_Y + 40.0;
    active.anchored_top_right = !local_focus || pointer.is_none() || overlaps_top_right_lane;
    ui.set_window_position(x, y);
    ui.set_window_size(HUD_WIN_W, HUD_WIN_H);
    active.needs_placement = false;
}

fn advance_hud_timer(active: &mut ActiveOtpHud, now: Instant, hovering_card: bool) -> (f32, f32, f32) {
    let dt = now.saturating_duration_since(active.last_tick_at);
    active.last_tick_at = now;
    if hovering_card {
        active.exit_started_at = None;
    } else if active.exit_started_at.is_none() {
        active.active_elapsed = active.active_elapsed.saturating_add(dt);
        if active.active_elapsed >= active.ttl {
            active.exit_started_at = Some(now);
        }
    }
    let enter_t = (now.saturating_duration_since(active.shown_at).as_secs_f32() / ENTER_ANIM_SECS)
        .clamp(0.0, 1.0);
    let exit_t = active.exit_started_at.map_or(0.0, |started| {
        (now.saturating_duration_since(started).as_secs_f32() / EXIT_ANIM_SECS).clamp(0.0, 1.0)
    });
    let remaining_fraction = if active.ttl.is_zero() {
        0.0
    } else {
        (1.0 - active.active_elapsed.as_secs_f32() / active.ttl.as_secs_f32()).clamp(0.0, 1.0)
    };
    (enter_t, exit_t, remaining_fraction)
}

/// Renders the non-focusing floating SMS OTP HUD and manages its hover-pausing countdown.
pub(crate) fn render_otp_hud(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    state: &mut OtpHudState,
    commands: &mut Vec<UiCommand>,
    close_hud: &mut bool,
) {
    let Some(active) = state.active.as_mut() else {
        *close_hud = true;
        return;
    };

    apply_pending_placement(ui, snap, active);

    let now = Instant::now();
    let (win_w, win_h) = ui.window_size();
    let pointer_local = ui.pointer();
    let base_card = card_rect(win_w, win_h, 0.0);
    let hovering_card = pointer_local.is_some_and(|(px, py)| base_card.contains(px, py));

    let (enter_t, exit_t, remaining_fraction) = advance_hud_timer(active, now, hovering_card);
    if exit_t >= 1.0 {
        state.clear();
        *close_hud = true;
        return;
    }

    let enter_eased = ease_out_cubic(enter_t);
    let card = card_rect(win_w, win_h, (1.0 - enter_eased) * 6.0);
    let close_rect = close_button_rect(card);
    let action_rect = action_button_rect(card, active.materialized);
    let hovering_close = pointer_local.is_some_and(|(px, py)| close_rect.contains(px, py));
    let hovering_action = pointer_local.is_some_and(|(px, py)| action_rect.contains(px, py));

    let masked = snap.otp_hud_hide_digits && !hovering_card;
    let display_code = if masked {
        format_otp_masked(&active.code)
    } else {
        format_otp_display(&active.code)
    };
    let paste_hint = if cfg!(target_os = "macos") {
        "⌘V"
    } else {
        "Ctrl+V"
    };
    let subtitle = if active.materialized {
        if masked {
            format!("来自 {} · 悬停查看 · {paste_hint}", active.source_name)
        } else {
            format!("来自 {} · {paste_hint} 粘贴", active.source_name)
        }
    } else {
        format!("来自 {} · 点击右侧复制", active.source_name)
    };

    let frame = HudPaintFrame {
        card,
        action_rect,
        close_rect,
        display_code: &display_code,
        subtitle: &subtitle,
        materialized: active.materialized,
        just_manually_copied: active.manually_copied_at.is_some(),
        masked,
        hovering_card,
        hovering_action,
        hovering_close,
        alpha: enter_eased * (1.0 - exit_t),
        remaining_fraction,
    };

    let resp = ui
        .canvas(Sizing::FILL, Sizing::FILL)
        .track_pointer()
        .paint(|p| paint_otp_hud(p, &frame));

    if hovering_close || hovering_action {
        ui.set_cursor(CursorIcon::Pointer);
    }

    if resp.clicked() {
        if hovering_close {
            state.clear();
            *close_hud = true;
            return;
        }
        if hovering_action {
            commands.push(UiCommand::CopyOtpFromHud {
                offer_id: active.offer_id,
                code: SecretOtp(active.code.clone()),
            });
            active.materialized = true;
            active.manually_copied_at = Some(now);
            active.active_elapsed = Duration::ZERO;
            active.ttl = POST_MANUAL_COPY_TTL;
            active.exit_started_at = None;
            ui.request_repaint();
            return;
        }
    }

    if enter_t < 1.0 || active.exit_started_at.is_some() {
        ui.request_repaint();
    } else if !hovering_card {
        ui.request_repaint_after(Duration::from_millis(33));
    }
}

fn paint_otp_hud(p: &mut Painter<'_>, frame: &HudPaintFrame<'_>) {
    let theme = *p.theme();
    let radius = 14.0;
    let blue = brand_ink(&theme);
    let wash = brand_wash(&theme);
    let card = frame.card;
    let alpha = frame.alpha;

    // Smooth 4-layer ambient elevation shadow aligned with the desktop floating capsule dock
    // (clipped safely inside transparent SHADOW_PAD).
    for (spread, oy, s_alpha) in [
        (4.0_f32, 6.0_f32, 0.032_f32),
        (2.4, 4.2, 0.052),
        (1.2, 2.5, 0.075),
        (0.0, 1.2, 0.095),
    ] {
        p.rounded(
            Rect::new(
                card.x - spread * 0.5,
                card.y + oy,
                card.w + spread,
                card.h + spread * 0.4,
            ),
            radius + spread * 0.35,
            Color::hex(0x0F172A).alpha(s_alpha * alpha),
        );
    }

    // 1px outer border + light surface fill (DESIGN.md light tokens).
    let border_col = if frame.hovering_card {
        theme.border_strong.alpha(alpha)
    } else {
        theme.border.alpha(alpha)
    };
    p.rounded(
        Rect::new(card.x - 1.0, card.y - 1.0, card.w + 2.0, card.h + 2.0),
        radius + 1.0,
        border_col,
    );
    p.rounded(card, radius, theme.surface.alpha(0.98 * alpha));

    // Left cobalt icon badge.
    let badge = Rect::new(card.x + 11.0, card.y + (card.h - 34.0) * 0.5, 34.0, 34.0);
    p.rounded(badge, 9.0, wash.alpha(alpha));
    p.icon(
        IconName::Key,
        Rect::new(badge.x + 8.5, badge.y + 8.5, 17.0, 17.0),
        blue.alpha(alpha),
    );

    // Center text column.
    let text_x = card.x + 54.0;
    let text_max_w = (frame.action_rect.x - text_x - 8.0).max(60.0);
    let code_font = Font::mono(17.5).bold();
    let code_color = if frame.masked {
        theme.muted_foreground.alpha(alpha)
    } else {
        theme.foreground.alpha(alpha)
    };
    let short_code = truncate_to_width(p, code_font, frame.display_code, text_max_w);
    p.text(code_font, (text_x, card.y + 10.5), &short_code, code_color);

    let sub_font = Font::ui(11.0);
    let short_sub = truncate_to_width(p, sub_font, frame.subtitle, text_max_w);
    p.text(
        sub_font,
        (text_x, card.y + 34.0),
        &short_sub,
        theme.muted_foreground.alpha(alpha),
    );

    paint_action_and_close(p, frame, blue, wash);

    // Subtle 2px auto-dismiss countdown strip along the bottom edge of the card.
    let track = Rect::new(card.x + 14.0, card.y + card.h - 3.0, card.w - 28.0, 2.0);
    p.rounded(track, 1.0, theme.muted.alpha(0.75 * alpha));
    let fill_w = (track.w * frame.remaining_fraction).max(0.0);
    if fill_w >= 1.0 {
        let progress_col = if frame.just_manually_copied {
            Color::hex(0x16A34A).alpha(0.55 * alpha)
        } else {
            blue.alpha(0.42 * alpha)
        };
        p.rounded(Rect::new(track.x, track.y, fill_w, track.h), 1.0, progress_col);
    }
}

fn paint_action_and_close(
    p: &mut Painter<'_>,
    frame: &HudPaintFrame<'_>,
    blue: Color,
    wash: Color,
) {
    let theme = *p.theme();
    let alpha = frame.alpha;
    let action_rect = frame.action_rect;
    let close_rect = frame.close_rect;
    let action_font = Font::ui(11.0).bold();

    if frame.materialized {
        if frame.hovering_action && !frame.just_manually_copied {
            p.rounded(
                Rect::new(
                    action_rect.x - 1.0,
                    action_rect.y - 1.0,
                    action_rect.w + 2.0,
                    action_rect.h + 2.0,
                ),
                9.0,
                blue.alpha(0.55 * alpha),
            );
            p.rounded(action_rect, 8.0, wash.alpha(alpha));
            paint_pill_content(p, action_rect, IconName::Copy, "重复制", action_font, blue.alpha(alpha));
        } else {
            p.rounded(
                Rect::new(
                    action_rect.x - 1.0,
                    action_rect.y - 1.0,
                    action_rect.w + 2.0,
                    action_rect.h + 2.0,
                ),
                9.0,
                Color::hex(0xBBF7D0).alpha(alpha),
            );
            p.rounded(action_rect, 8.0, Color::hex(0xECFDF3).alpha(alpha));
            paint_pill_content(
                p,
                action_rect,
                IconName::Check,
                "已复制",
                action_font,
                Color::hex(0x15803D).alpha(alpha),
            );
        }
    } else {
        let fill = if frame.hovering_action {
            Color::hex(0x2144DD)
        } else {
            blue
        };
        p.rounded(action_rect, 8.0, fill.alpha(alpha));
        paint_pill_content(
            p,
            action_rect,
            IconName::Copy,
            "复制",
            action_font,
            Color::hex(0xFFFFFF).alpha(alpha),
        );
    }

    if frame.hovering_close {
        p.rounded(close_rect, 6.0, theme.muted.alpha(alpha));
    }
    p.icon(
        IconName::Close,
        Rect::new(close_rect.x + 5.5, close_rect.y + 5.5, 13.0, 13.0),
        if frame.hovering_close {
            theme.foreground.alpha(alpha)
        } else {
            theme.muted_foreground.alpha(alpha)
        },
    );
}

fn paint_pill_content(
    p: &mut Painter<'_>,
    rect: Rect,
    icon: IconName,
    label: &str,
    font: Font,
    color: Color,
) {
    let icon_sz = 11.5;
    let gap = 4.0;
    let label_w = p.measure(font, label);
    let content_w = icon_sz + gap + label_w;
    let start_x = rect.x + ((rect.w - content_w) * 0.5).max(4.0);
    let cy = rect.y + rect.h * 0.5;
    p.icon(icon, Rect::new(start_x, cy - icon_sz * 0.5, icon_sz, icon_sz), color);
    p.text(font, (start_x + icon_sz + gap, cy - 6.5), label, color);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_masks_otps_cleanly() {
        assert_eq!(format_otp_display("482910"), "482 910");
        assert_eq!(format_otp_display(" 48291035 "), "4829 1035");
        assert_eq!(format_otp_display("4829"), "4829");
        assert_eq!(format_otp_display("A1B2C3"), "A1B2C3");

        assert_eq!(format_otp_masked("482910"), "••• •••");
        assert_eq!(format_otp_masked("48291035"), "•••• ••••");
        assert_eq!(format_otp_masked("4829"), "••••");
    }

    #[test]
    fn places_above_right_of_pointer_and_flips_near_screen_edges() {
        let primary = MonitorRects {
            bounds: Rect::new(0.0, 0.0, 1440.0, 900.0),
            work_area: Rect::new(0.0, 28.0, 1440.0, 820.0),
        };
        let secondary = MonitorRects {
            bounds: Rect::new(1440.0, 0.0, 1920.0, 1080.0),
            work_area: Rect::new(1440.0, 28.0, 1920.0, 1000.0),
        };
        let monitors = [primary, secondary];

        // Normal center pointer: above-right offset by 18px.
        let (wx, wy) = resolve_hud_window_origin(Some((500.0, 400.0)), true, &monitors, None);
        assert_eq!(wx + SHADOW_PAD, 500.0 + CURSOR_OFFSET_X);
        assert_eq!(wy + SHADOW_PAD, 400.0 - CARD_H - CURSOR_OFFSET_Y);

        // Near top-right edge of primary monitor: flips left and below pointer.
        let (wx2, wy2) = resolve_hud_window_origin(Some((1400.0, 45.0)), true, &monitors, None);
        let card_x2 = wx2 + SHADOW_PAD;
        let card_y2 = wy2 + SHADOW_PAD;
        assert!(card_x2 + CARD_W <= primary.work_area.x + primary.work_area.w - EDGE_MARGIN);
        assert!(card_x2 < 1400.0);
        assert_eq!(card_y2, 45.0 + CURSOR_FLIP_BELOW_Y);

        // Pointer on secondary monitor uses secondary work area.
        let (wx3, wy3) = resolve_hud_window_origin(Some((2000.0, 500.0)), true, &monitors, None);
        assert_eq!(wx3 + SHADOW_PAD, 2000.0 + CURSOR_OFFSET_X);
        assert_eq!(wy3 + SHADOW_PAD, 500.0 - CARD_H - CURSOR_OFFSET_Y);
    }

    #[test]
    fn falls_back_to_primary_top_right_when_focus_is_remote() {
        let primary = MonitorRects {
            bounds: Rect::new(0.0, 0.0, 1440.0, 900.0),
            work_area: Rect::new(0.0, 28.0, 1440.0, 820.0),
        };
        let (wx, wy) =
            resolve_hud_window_origin(Some((720.0, 450.0)), false, &[primary], None);
        assert_eq!(
            wx + SHADOW_PAD,
            1440.0 - CARD_W - FALLBACK_TOP_RIGHT_MARGIN
        );
        assert_eq!(wy + SHADOW_PAD, 28.0 + FALLBACK_TOP_RIGHT_MARGIN);
    }

    #[test]
    fn clear_wipes_in_memory_code_and_debug_redacts() {
        let mut state = OtpHudState::default();
        state.show(
            OtpHudEvent {
                offer_id: 42,
                source_name: "iPhone".to_owned(),
                code: SecretOtp("482910".to_owned()),
                materialized: true,
            },
            Some((300.0, 300.0)),
        );
        let debug_str = format!("{state:?}");
        assert!(!debug_str.contains("482910"));
        assert!(debug_str.contains("[REDACTED]"));
        state.clear();
        assert!(state.active.is_none());
    }

    #[test]
    fn hover_pauses_countdown_and_resumes_when_leaving() {
        let mut state = OtpHudState::default();
        state.show(
            OtpHudEvent {
                offer_id: 7,
                source_name: "iPhone".to_owned(),
                code: SecretOtp("482910".to_owned()),
                materialized: true,
            },
            None,
        );
        let active = state.active.as_mut().unwrap();
        let t0 = active.shown_at;
        let (_, exit1, rem1) = advance_hud_timer(active, t0 + Duration::from_secs(2), false);
        assert_eq!(exit1, 0.0);
        assert!(rem1 < 0.6 && rem1 > 0.5);

        // Hovering for 10s must not advance active_elapsed or start exit.
        let (_, exit2, rem2) = advance_hud_timer(active, t0 + Duration::from_secs(12), true);
        assert_eq!(exit2, 0.0);
        assert!((rem2 - rem1).abs() < 1e-4);

        // Leaving hover and waiting 3s finishes the remaining ~2.5s TTL and starts exit.
        let (_, _, rem3) = advance_hud_timer(active, t0 + Duration::from_secs(15), false);
        assert_eq!(rem3, 0.0);
        assert!(active.exit_started_at.is_some());
    }

    #[test]
    fn occupies_primary_top_right_clears_after_windows_cursor_placement_elsewhere() {
        let snap = AppSnapshot::default();
        let mut state = OtpHudState::default();
        assert!(!state.occupies_primary_top_right(&snap));

        // On Windows `pointer_hint` starts as `None`, conservatively assuming top-right before placement.
        state.show(
            OtpHudEvent {
                offer_id: 9,
                source_name: "iPhone".to_owned(),
                code: SecretOtp("123456".to_owned()),
                materialized: true,
            },
            None,
        );
        assert!(state.occupies_primary_top_right(&snap));

        // Once `apply_pending_placement` queries the OS pointer and places the card away from
        // primary top-right (`needs_placement = false`, `anchored_top_right = false`), notify HUD
        // must no longer stay falsely offset downward.
        let active = state.active.as_mut().unwrap();
        active.needs_placement = false;
        active.anchored_top_right = false;
        assert!(!state.occupies_primary_top_right(&snap));
    }
}
