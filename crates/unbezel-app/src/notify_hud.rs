//! Non-focusing floating cross-device notification HUD anchored in the primary
//! monitor's top-right work area.
//!
//! Design goals ("不用抓全文" privacy-first alerts):
//! - Memory-only view state: never persists notifications to disk and redacts optional
//!   summaries in `Debug` output so raw text never leaks into logs or diagnostic bundles.
//! - Stacks up to 3 active light-theme cards (`DESIGN.md` tokens) inside one transparent,
//!   non-focusing floating window, offsetting cleanly below an active top-right OTP HUD.
//! - Coalesces repeated alerts for the same `(peer_id, app_id)` in place without duplicating.
//! - Hovering any card pauses countdowns for the entire stack so cards never shift under the
//!   pointer while clicking 「进入画面」 / 「手机小窗」 / Mute / Dismiss.
//! - Clicking 「进入画面」 (or 「手机小窗」 for mobile peers) emits `UiCommand::EnterRemoteWorkspace`
//!   reusing the exact same workspace-entry flow as Workspace / Switcher, and dismisses the card.

use std::time::{Duration, Instant};

use cpui::{Color, CursorIcon, Font, IconName, Options, Painter, Rect, Sizing, Ui, Window};
use unbezel_proto::DisplaySpec;

use crate::backend::{NotifyHudEvent, UiCommand};
use crate::config::AppConfig;
use crate::otp_hud::TOP_RIGHT_CLEARANCE_Y;
use crate::state::AppSnapshot;
use crate::{brand_ink, brand_wash, truncate_to_width};

pub(crate) const MAX_VISIBLE_CARDS: usize = 3;
pub(crate) const DEFAULT_NOTIFY_TTL: Duration = Duration::from_millis(6_000);

const CARD_W: f32 = 368.0;
const CARD_H: f32 = 66.0;
const CARD_GAP: f32 = 10.0;
const SHADOW_PAD: f32 = 12.0;
const HUD_WIN_W: f32 = CARD_W + SHADOW_PAD * 2.0;

const EDGE_MARGIN: f32 = 12.0;
const TOP_RIGHT_MARGIN: f32 = 16.0;

const ENTER_ANIM_SECS: f32 = 0.16;
const EXIT_ANIM_SECS: f32 = 0.18;

const MAX_HINT_CHARS: usize = 48;
const MAX_LABEL_CHARS: usize = 48;

pub(crate) fn notify_hud_window() -> Window {
    Window::named("unbezel_notify_hud")
}

/// Monitor geometry used for deterministic multi-screen HUD placement and unit tests.
#[derive(Debug, Clone, Copy)]
struct MonitorRects {
    work_area: Rect,
}

/// Configuration view used by `should_suppress_peer_notification`.
/// Implemented for both `AppConfig` (backend) and `AppSnapshot` (UI frontend).
pub(crate) trait NotifyPrefsView {
    fn cross_device_notify_receive(&self) -> bool;
    fn is_notify_app_muted(&self, app_id: &str) -> bool;
}

impl NotifyPrefsView for AppConfig {
    fn cross_device_notify_receive(&self) -> bool {
        self.cross_device_notify_receive
    }

    fn is_notify_app_muted(&self, app_id: &str) -> bool {
        self.is_notify_app_muted(app_id)
    }
}

impl NotifyPrefsView for AppSnapshot {
    fn cross_device_notify_receive(&self) -> bool {
        self.cross_device_notify_receive
    }

    fn is_notify_app_muted(&self, app_id: &str) -> bool {
        self.is_notify_app_muted(app_id)
    }
}

/// Returns `true` when an incoming cross-device notification from `peer_id` / `app_id`
/// should be silently suppressed rather than popped onto the floating HUD.
///
/// Suppresses when:
/// - Receiving cross-device notifications is disabled (`!config.cross_device_notify_receive()`),
/// - `app_id` is muted in `config.cross_device_notify_muted_apps`,
/// - `peer_id` is empty or refers to the local device itself,
/// - The user's keyboard/mouse focus is already on `peer_id` (`snap.active_focus == peer_id`), or
/// - The user is actively viewing `peer_id` in a standalone remote viewer, slide viewport, or
///   visible phone drawer (`active_viewing_peers`).
pub(crate) fn should_suppress_peer_notification<C: NotifyPrefsView>(
    snap: &AppSnapshot,
    peer_id: &str,
    app_id: &str,
    active_viewing_peers: &[String],
    config: &C,
) -> bool {
    if !config.cross_device_notify_receive() {
        return true;
    }
    if !app_id.trim().is_empty() && config.is_notify_app_muted(app_id) {
        return true;
    }
    let peer = peer_id.trim();
    if peer.is_empty() {
        return true;
    }
    if snap
        .local_device
        .as_ref()
        .is_some_and(|d| d.id.as_str() == peer)
    {
        return true;
    }
    if snap.active_focus == peer {
        return true;
    }
    if active_viewing_peers.iter().any(|id| id == peer) {
        return true;
    }
    false
}

/// Returns `true` for control, bidi-override, BOM, or Unicode line/paragraph separator characters
/// that must never appear in single-line HUD labels or hints.
const fn is_forbidden_hud_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

/// Sanitizes metadata into a single concise line (stripping newlines, control characters,
/// and Unicode bidi overrides) so multi-line message bodies or spoofing characters can never
/// appear in the notification HUD.
pub(crate) fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    let first_line = raw
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("");
    let mut out = String::new();
    let mut prev_space = false;
    let mut count = 0usize;
    for ch in first_line.chars() {
        if is_forbidden_hud_char(ch) {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                if count >= max_chars {
                    break;
                }
                out.push(' ');
                count += 1;
                prev_space = true;
            }
        } else {
            if count >= max_chars {
                break;
            }
            out.push(ch);
            count += 1;
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

/// Formats Line 2 metadata hint (`summary`, `N 条新消息`, `99+ 条新消息`, or `有新消息`).
pub(crate) fn format_notification_hint(summary: Option<&str>, unread_count: Option<u32>) -> String {
    if let Some(raw) = summary {
        let clean = sanitize_single_line(raw, MAX_HINT_CHARS);
        if !clean.is_empty() {
            return clean;
        }
    }
    match unread_count {
        Some(n) if n > 99 => "99+ 条新消息".to_owned(),
        Some(n) if n > 0 => format!("{n} 条新消息"),
        _ => "有新消息".to_owned(),
    }
}

/// In-memory view model for a single active cross-device notification card.
#[derive(Clone)]
pub(crate) struct NotifyHudItem {
    pub(crate) notification_id: String,
    pub(crate) peer_id: String,
    pub(crate) peer_name: String,
    pub(crate) peer_is_mobile: bool,
    pub(crate) app_id: String,
    pub(crate) app_name: String,
    pub(crate) summary: Option<String>,
    pub(crate) unread_count: Option<u32>,
    pub(crate) received_at: Instant,
    pub(crate) last_tick_at: Instant,
    pub(crate) ttl: Duration,
    pub(crate) active_elapsed: Duration,
    pub(crate) exit_started_at: Option<Instant>,
}

impl std::fmt::Debug for NotifyHudItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotifyHudItem")
            .field("notification_id", &self.notification_id)
            .field("peer_id", &self.peer_id)
            .field("peer_name", &self.peer_name)
            .field("peer_is_mobile", &self.peer_is_mobile)
            .field("app_id", &self.app_id)
            .field("app_name", &self.app_name)
            .field("summary", &self.summary.as_ref().map(|_| "[REDACTED]"))
            .field("unread_count", &self.unread_count)
            .field("active_elapsed", &self.active_elapsed)
            .field("ttl", &self.ttl)
            .field("exiting", &self.exit_started_at.is_some())
            .finish_non_exhaustive()
    }
}

impl NotifyHudItem {
    fn matches_coalesce_key(&self, peer_id: &str, app_id: &str, app_name: &str) -> bool {
        if self.peer_id != peer_id {
            return false;
        }
        let incoming_app = app_id.trim();
        let existing_app = self.app_id.trim();
        if !incoming_app.is_empty() && !existing_app.is_empty() {
            return existing_app.eq_ignore_ascii_case(incoming_app);
        }
        let incoming_name = app_name.trim();
        !incoming_name.is_empty() && self.app_name.trim().eq_ignore_ascii_case(incoming_name)
    }

    pub(crate) fn primary_action_label(&self) -> &'static str {
        if self.peer_is_mobile {
            "手机小窗"
        } else {
            "进入画面"
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct NotifyHudState {
    pub(crate) items: Vec<NotifyHudItem>,
    pub(crate) needs_placement: bool,
    last_otp_offset: bool,
    last_placed_count: usize,
}

impl NotifyHudState {
    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn visible_count(&self) -> usize {
        self.items.len().min(MAX_VISIBLE_CARDS)
    }

    pub(crate) fn push(&mut self, event: NotifyHudEvent) {
        self.push_at(event, Instant::now());
    }

    /// Inserts or coalesces an incoming notification in memory.
    ///
    /// - Coalesces in place when an active card already matches `(peer_id, app_id)` (updating
    ///   `unread_count` / `summary` / labels and resetting the TTL timer without duplicating).
    /// - Caps visible cards at `MAX_VISIBLE_CARDS` (3), keeping the newest on top and evicting
    ///   the oldest card from the bottom.
    pub(crate) fn push_at(&mut self, event: NotifyHudEvent, now: Instant) {
        let peer_id = event.peer_id.trim().to_owned();
        if peer_id.is_empty() {
            return;
        }
        let peer_name = {
            let clean = sanitize_single_line(&event.peer_name, MAX_LABEL_CHARS);
            if clean.is_empty() {
                peer_id.clone()
            } else {
                clean
            }
        };
        let app_id = sanitize_single_line(&event.app_id, 128);
        let app_name = {
            let clean = sanitize_single_line(&event.app_name, MAX_LABEL_CHARS);
            if clean.is_empty() {
                if app_id.is_empty() {
                    "应用提醒".to_owned()
                } else {
                    app_id.clone()
                }
            } else {
                clean
            }
        };
        let summary = event
            .summary
            .as_deref()
            .map(|s| sanitize_single_line(s, MAX_HINT_CHARS))
            .filter(|s| !s.is_empty());

        if let Some(existing) = self
            .items
            .iter_mut()
            .find(|item| item.matches_coalesce_key(&peer_id, &app_id, &app_name))
        {
            if !event.notification_id.trim().is_empty() {
                existing.notification_id = event.notification_id;
            }
            existing.peer_name = peer_name;
            existing.peer_is_mobile = event.peer_is_mobile;
            if !app_id.is_empty() {
                existing.app_id = app_id;
            }
            existing.app_name = app_name;
            existing.summary = summary;
            existing.unread_count = event.unread_count;
            existing.last_tick_at = now;
            existing.ttl = DEFAULT_NOTIFY_TTL;
            existing.active_elapsed = Duration::ZERO;
            if existing.exit_started_at.is_some() {
                existing.exit_started_at = None;
                existing.received_at = now;
            }
            return;
        }

        self.items.insert(
            0,
            NotifyHudItem {
                notification_id: event.notification_id,
                peer_id,
                peer_name,
                peer_is_mobile: event.peer_is_mobile,
                app_id,
                app_name,
                summary,
                unread_count: event.unread_count,
                received_at: now,
                last_tick_at: now,
                ttl: DEFAULT_NOTIFY_TTL,
                active_elapsed: Duration::ZERO,
                exit_started_at: None,
            },
        );
        if self.items.len() > MAX_VISIBLE_CARDS {
            self.items.truncate(MAX_VISIBLE_CARDS);
        }
        self.needs_placement = true;
    }

    pub(crate) fn dismiss_by_id(&mut self, peer_id: &str, notification_id: &str) -> bool {
        let nid = notification_id.trim();
        if nid.is_empty() {
            return false;
        }
        let peer = peer_id.trim();
        let before = self.items.len();
        self.items.retain(|item| {
            let id_match = item.notification_id == nid;
            let peer_match = peer.is_empty() || item.peer_id == peer;
            !(id_match && peer_match)
        });
        let changed = self.items.len() != before;
        if changed {
            self.needs_placement = true;
        }
        changed
    }

    pub(crate) fn dismiss_by_app(&mut self, peer_id: &str, app_id: &str) -> usize {
        let app = app_id.trim();
        if app.is_empty() {
            return 0;
        }
        let peer = peer_id.trim();
        let before = self.items.len();
        self.items.retain(|item| {
            let peer_match = peer.is_empty() || item.peer_id == peer;
            let app_match = item.app_id.trim().eq_ignore_ascii_case(app);
            !(peer_match && app_match)
        });
        let removed = before - self.items.len();
        if removed > 0 {
            self.needs_placement = true;
        }
        removed
    }

    pub(crate) fn dismiss_by_app_all_peers(&mut self, app_id: &str) -> usize {
        self.dismiss_by_app("", app_id)
    }

    pub(crate) fn dismiss_all_from_peer(&mut self, peer_id: &str) -> usize {
        let peer = peer_id.trim();
        if peer.is_empty() {
            return 0;
        }
        let before = self.items.len();
        self.items.retain(|item| item.peer_id != peer);
        let removed = before - self.items.len();
        if removed > 0 {
            self.needs_placement = true;
        }
        removed
    }

    pub(crate) fn dismiss_at_index(&mut self, index: usize) -> Option<NotifyHudItem> {
        if index < self.items.len() {
            self.needs_placement = true;
            Some(self.items.remove(index))
        } else {
            None
        }
    }

    pub(crate) fn clear(&mut self) {
        self.items.clear();
        self.needs_placement = false;
        self.last_placed_count = 0;
    }
}

pub(crate) fn stack_window_height(card_count: usize) -> f32 {
    let n = card_count.clamp(1, MAX_VISIBLE_CARDS) as f32;
    n * CARD_H + (n - 1.0) * CARD_GAP + SHADOW_PAD * 2.0
}

pub(crate) fn logical_fallback_area(display: Option<DisplaySpec>) -> Rect {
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
    let bottom = if cfg!(target_os = "macos") {
        52.0
    } else {
        44.0
    };
    Rect::new(0.0, top, sw, (sh - top - bottom).max(200.0))
}

/// Computes `(window_x, window_y, window_w, window_h)` anchored in the primary monitor's
/// top-right work area, shifting below an active top-right OTP HUD when `otp_hud_in_top_right`.
fn resolve_notify_hud_geometry(
    card_count: usize,
    otp_hud_in_top_right: bool,
    monitors: &[MonitorRects],
    fallback_display: Option<DisplaySpec>,
) -> (f32, f32, f32, f32) {
    let area = monitors
        .first()
        .map_or_else(|| logical_fallback_area(fallback_display), |m| m.work_area);
    let win_w = HUD_WIN_W;
    let win_h = stack_window_height(card_count);
    let stack_h = win_h - SHADOW_PAD * 2.0;

    let min_x = area.x + EDGE_MARGIN;
    let card_x = (area.x + area.w - CARD_W - TOP_RIGHT_MARGIN).max(min_x);
    let min_y = area.y + EDGE_MARGIN;
    let max_y = (area.y + area.h - stack_h - EDGE_MARGIN).max(min_y);
    let otp_offset = if otp_hud_in_top_right {
        TOP_RIGHT_CLEARANCE_Y
    } else {
        0.0
    };
    let card_y = (area.y + TOP_RIGHT_MARGIN + otp_offset).clamp(min_y, max_y);

    (card_x - SHADOW_PAD, card_y - SHADOW_PAD, win_w, win_h)
}

pub(crate) fn notify_hud_window_options(
    snap: &AppSnapshot,
    card_count: usize,
    otp_hud_in_top_right: bool,
) -> Options {
    let display = snap.local_device.as_ref().map(|d| d.display);
    let (x, y, w, h) = resolve_notify_hud_geometry(card_count, otp_hud_in_top_right, &[], display);
    crate::desktop_window("Unbezel 跨设备通知")
        .size(w, h)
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

fn card_rect_at(win_w: f32, index: usize, y_offset: f32) -> Rect {
    let x = ((win_w - CARD_W) * 0.5).max(0.0);
    let y = SHADOW_PAD + (index as f32) * (CARD_H + CARD_GAP) + y_offset;
    Rect::new(x, y.max(0.0), CARD_W.min(win_w), CARD_H)
}

fn close_button_rect(card: Rect) -> Rect {
    Rect::new(
        card.x + card.w - 32.0,
        card.y + (card.h - 24.0) * 0.5,
        24.0,
        24.0,
    )
}

fn mute_button_rect(card: Rect, has_app_id: bool) -> Option<Rect> {
    if !has_app_id {
        return None;
    }
    let close = close_button_rect(card);
    Some(Rect::new(
        close.x - 26.0,
        card.y + (card.h - 24.0) * 0.5,
        24.0,
        24.0,
    ))
}

fn action_button_rect(card: Rect, has_app_id: bool) -> Rect {
    let w = 78.0;
    let h = 28.0;
    let right_anchor =
        mute_button_rect(card, has_app_id).map_or_else(|| close_button_rect(card).x, |r| r.x);
    Rect::new(right_anchor - 6.0 - w, card.y + (card.h - h) * 0.5, w, h)
}

fn advance_item_timer(item: &mut NotifyHudItem, now: Instant, paused: bool) -> (f32, f32, f32) {
    let dt = now.saturating_duration_since(item.last_tick_at);
    item.last_tick_at = now;
    if paused {
        item.exit_started_at = None;
    } else if item.exit_started_at.is_none() {
        item.active_elapsed = item.active_elapsed.saturating_add(dt);
        if item.active_elapsed >= item.ttl {
            item.exit_started_at = Some(now);
        }
    }
    let enter_t = (now
        .saturating_duration_since(item.received_at)
        .as_secs_f32()
        / ENTER_ANIM_SECS)
        .clamp(0.0, 1.0);
    let exit_t = item.exit_started_at.map_or(0.0, |started| {
        (now.saturating_duration_since(started).as_secs_f32() / EXIT_ANIM_SECS).clamp(0.0, 1.0)
    });
    let remaining_fraction = if item.ttl.is_zero() {
        0.0
    } else {
        (1.0 - item.active_elapsed.as_secs_f32() / item.ttl.as_secs_f32()).clamp(0.0, 1.0)
    };
    (enter_t, exit_t, remaining_fraction)
}

fn apply_placement_if_needed(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    state: &mut NotifyHudState,
    otp_hud_in_top_right: bool,
) {
    let count = state.visible_count();
    if count == 0 {
        return;
    }
    if !state.needs_placement
        && state.last_otp_offset == otp_hud_in_top_right
        && state.last_placed_count == count
    {
        return;
    }
    let monitors: Vec<MonitorRects> = ui
        .monitors()
        .iter()
        .map(|m| MonitorRects {
            work_area: m.work_area,
        })
        .collect();
    let display = snap.local_device.as_ref().map(|d| d.display);
    let (x, y, w, h) = resolve_notify_hud_geometry(count, otp_hud_in_top_right, &monitors, display);
    ui.set_window_position(x, y);
    ui.set_window_size(w, h);
    state.needs_placement = false;
    state.last_otp_offset = otp_hud_in_top_right;
    state.last_placed_count = count;
}

struct CardPaintFrame {
    card: Rect,
    action_rect: Rect,
    mute_rect: Option<Rect>,
    close_rect: Rect,
    peer_name: String,
    peer_is_mobile: bool,
    app_name: String,
    hint: String,
    action_label: &'static str,
    hovering_card: bool,
    hovering_action: bool,
    hovering_mute: bool,
    hovering_close: bool,
    alpha: f32,
    remaining_fraction: f32,
}

fn resolve_entry_as_window(snap: &AppSnapshot, peer_id: &str) -> bool {
    snap.peer_by_id(peer_id)
        .is_some_and(|p| !p.device.role.accepts_edge_crossing())
}

/// Renders the stacked non-focusing cross-device notification HUD window and manages
/// hover-pausing countdowns, coalesced updates, and one-click workspace entry.
pub(crate) fn render_notify_hud(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    state: &mut NotifyHudState,
    otp_hud_in_top_right: bool,
    commands: &mut Vec<UiCommand>,
    close_hud: &mut bool,
) {
    render_notify_hud_at(
        ui,
        snap,
        state,
        otp_hud_in_top_right,
        Instant::now(),
        commands,
        close_hud,
    );
}

pub(crate) fn render_notify_hud_at(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    state: &mut NotifyHudState,
    otp_hud_in_top_right: bool,
    now: Instant,
    commands: &mut Vec<UiCommand>,
    close_hud: &mut bool,
) {
    if state.items.is_empty() {
        *close_hud = true;
        return;
    }

    apply_placement_if_needed(ui, snap, state, otp_hud_in_top_right);

    let (win_w, _win_h) = ui.window_size();
    let pointer_local = ui.pointer();
    let visible_len = state.visible_count();

    let hovering_any_card = pointer_local.is_some_and(|(px, py)| {
        (0..visible_len).any(|idx| card_rect_at(win_w, idx, 0.0).contains(px, py))
    });

    // Advance timers for every active card; pause all cards while pointer hovers any card
    // in the stack so upper cards never collapse and shift lower buttons mid-click.
    let mut frames_meta: Vec<(f32, f32, f32)> = Vec::with_capacity(visible_len);
    let mut expired_indices: Vec<usize> = Vec::new();
    for (idx, item) in state.items.iter_mut().take(MAX_VISIBLE_CARDS).enumerate() {
        let (enter_t, exit_t, rem) = advance_item_timer(item, now, hovering_any_card);
        if exit_t >= 1.0 {
            expired_indices.push(idx);
        }
        frames_meta.push((enter_t, exit_t, rem));
    }

    let mut any_animating = false;
    if !expired_indices.is_empty() {
        for idx in expired_indices.into_iter().rev() {
            state.dismiss_at_index(idx);
            frames_meta.remove(idx);
        }
        if state.items.is_empty() {
            *close_hud = true;
            return;
        }
        apply_placement_if_needed(ui, snap, state, otp_hud_in_top_right);
        any_animating = true;
    }

    let mut cards: Vec<CardPaintFrame> = Vec::with_capacity(state.visible_count());
    let mut any_interactive_hover = false;
    let mut hovered_hit: Option<(usize, HitTarget)> = None;

    for (idx, (item, (enter_t, exit_t, remaining_fraction))) in state
        .items
        .iter()
        .take(MAX_VISIBLE_CARDS)
        .zip(frames_meta)
        .enumerate()
    {
        if enter_t < 1.0 || item.exit_started_at.is_some() {
            any_animating = true;
        }
        let (frame, hit) = build_card_paint_frame(
            item,
            win_w,
            idx,
            enter_t,
            exit_t,
            remaining_fraction,
            pointer_local,
        );
        if let Some(target) = hit {
            any_interactive_hover = true;
            hovered_hit = Some((idx, target));
        }
        cards.push(frame);
    }

    let resp = ui
        .canvas(Sizing::FILL, Sizing::FILL)
        .track_pointer()
        .paint(|p| {
            for frame in &cards {
                paint_notify_card(p, frame);
            }
        });

    if any_interactive_hover {
        ui.set_cursor(CursorIcon::Pointer);
    }

    if resp.clicked()
        && let Some((idx, target)) = hovered_hit
    {
        handle_notify_hud_click(
            ui,
            snap,
            state,
            otp_hud_in_top_right,
            idx,
            target,
            commands,
            close_hud,
        );
        return;
    }

    if any_animating {
        ui.request_repaint();
    } else if !hovering_any_card {
        ui.request_repaint_after(Duration::from_millis(33));
    }
}

fn build_card_paint_frame(
    item: &NotifyHudItem,
    win_w: f32,
    idx: usize,
    enter_t: f32,
    exit_t: f32,
    remaining_fraction: f32,
    pointer_local: Option<(f32, f32)>,
) -> (CardPaintFrame, Option<HitTarget>) {
    let enter_eased = ease_out_cubic(enter_t);
    let card = card_rect_at(win_w, idx, (1.0 - enter_eased) * 6.0);
    let has_app_id = !item.app_id.trim().is_empty();
    let close_rect = close_button_rect(card);
    let mute_rect = mute_button_rect(card, has_app_id);
    let action_rect = action_button_rect(card, has_app_id);

    let hovering_card = pointer_local.is_some_and(|(px, py)| card.contains(px, py));
    let hovering_close = pointer_local.is_some_and(|(px, py)| close_rect.contains(px, py));
    let hovering_mute =
        mute_rect.is_some_and(|r| pointer_local.is_some_and(|(px, py)| r.contains(px, py)));
    let hovering_action = pointer_local.is_some_and(|(px, py)| action_rect.contains(px, py));

    let hit = if hovering_close {
        Some(HitTarget::Close)
    } else if hovering_mute {
        Some(HitTarget::Mute)
    } else if hovering_action {
        Some(HitTarget::PrimaryAction)
    } else {
        None
    };

    let hint = if hovering_mute {
        "点击静音此应用提醒".to_owned()
    } else {
        format_notification_hint(item.summary.as_deref(), item.unread_count)
    };

    let frame = CardPaintFrame {
        card,
        action_rect,
        mute_rect,
        close_rect,
        peer_name: item.peer_name.clone(),
        peer_is_mobile: item.peer_is_mobile,
        app_name: item.app_name.clone(),
        hint,
        action_label: item.primary_action_label(),
        hovering_card,
        hovering_action,
        hovering_mute,
        hovering_close,
        alpha: enter_eased * (1.0 - exit_t),
        remaining_fraction,
    };
    (frame, hit)
}

#[allow(clippy::too_many_arguments)]
fn handle_notify_hud_click(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    state: &mut NotifyHudState,
    otp_hud_in_top_right: bool,
    idx: usize,
    target: HitTarget,
    commands: &mut Vec<UiCommand>,
    close_hud: &mut bool,
) {
    match target {
        HitTarget::Close => {
            state.dismiss_at_index(idx);
        }
        HitTarget::Mute => {
            if let Some(item) = state.items.get(idx) {
                let app_id = item.app_id.clone();
                if !app_id.trim().is_empty() {
                    commands.push(UiCommand::MuteCrossDeviceNotifyApp {
                        app_id: app_id.clone(),
                    });
                    state.dismiss_by_app_all_peers(&app_id);
                }
            }
        }
        HitTarget::PrimaryAction => {
            if let Some(item) = state.dismiss_at_index(idx) {
                let fingerprint = snap
                    .personal_fingerprint(&item.peer_id)
                    .map(str::to_owned)
                    .or_else(|| {
                        snap.peer_by_id(&item.peer_id)
                            .map(|p| p.fingerprint.clone())
                    });
                let as_window = resolve_entry_as_window(snap, &item.peer_id);
                commands.push(UiCommand::EnterRemoteWorkspace {
                    device_id: item.peer_id,
                    fingerprint,
                    as_window,
                });
            }
        }
    }
    if state.items.is_empty() {
        *close_hud = true;
    } else {
        apply_placement_if_needed(ui, snap, state, otp_hud_in_top_right);
        ui.request_repaint();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitTarget {
    PrimaryAction,
    Mute,
    Close,
}

fn paint_notify_card(p: &mut Painter<'_>, frame: &CardPaintFrame) {
    let theme = *p.theme();
    let radius = 14.0;
    let blue = brand_ink(&theme);
    let wash = brand_wash(&theme);
    let card = frame.card;
    let alpha = frame.alpha;

    // 4-layer ambient elevation shadow aligned with otp_hud.rs and DESIGN.md floating cards.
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

    // 1px outer border (#E5E9F0, #D0D5DD on hover) + light surface fill (#FFFFFF).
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

    // Left cobalt accent badge + subtle live cobalt indicator dot.
    let badge = Rect::new(card.x + 12.0, card.y + (card.h - 34.0) * 0.5, 34.0, 34.0);
    p.rounded(badge, 9.0, wash.alpha(alpha));
    let badge_icon = if frame.peer_is_mobile {
        IconName::Smartphone
    } else {
        IconName::Bell
    };
    p.icon(
        badge_icon,
        Rect::new(badge.x + 8.5, badge.y + 8.5, 17.0, 17.0),
        blue.alpha(alpha),
    );
    // Crisp 6px cobalt dot with subtle surface halo in badge top-right corner.
    let dot_x = badge.x + badge.w - 5.0;
    let dot_y = badge.y - 1.0;
    p.rounded(
        Rect::new(dot_x - 1.5, dot_y - 1.5, 9.0, 9.0),
        4.5,
        theme.surface.alpha(alpha),
    );
    p.rounded(Rect::new(dot_x, dot_y, 6.0, 6.0), 3.0, blue.alpha(alpha));

    // Center text column.
    let text_x = card.x + 56.0;
    let text_max_w = (frame.action_rect.x - text_x - 8.0).max(70.0);

    // Line 1: compact source device badge pill + bold app name (#14161C).
    let pill_font = Font::ui(10.5).bold();
    let max_pill_text_w = (text_max_w * 0.44).clamp(32.0, 82.0);
    let short_peer = truncate_to_width(p, pill_font, &frame.peer_name, max_pill_text_w);
    let peer_text_w = p.measure(pill_font, &short_peer);
    let pill_w = (peer_text_w + 10.0).min(max_pill_text_w + 10.0);
    let pill_h = 18.0;
    let pill_rect = Rect::new(text_x, card.y + 12.0, pill_w, pill_h);
    p.rounded(pill_rect, 6.0, wash.alpha(alpha));
    p.text(
        pill_font,
        (pill_rect.x + 5.0, pill_rect.y + 2.0),
        &short_peer,
        blue.alpha(alpha),
    );

    let app_x = pill_rect.x + pill_rect.w + 6.0;
    let app_max_w = (frame.action_rect.x - app_x - 8.0).max(32.0);
    let app_font = Font::ui(13.5).bold();
    let short_app = truncate_to_width(p, app_font, &frame.app_name, app_max_w);
    p.text(
        app_font,
        (app_x, card.y + 11.5),
        &short_app,
        theme.foreground.alpha(alpha),
    );

    // Line 2: concise metadata hint (#667085), strictly single-line.
    let hint_font = Font::ui(12.0);
    let short_hint = truncate_to_width(p, hint_font, &frame.hint, text_max_w);
    let hint_col = if frame.hovering_mute {
        blue.alpha(alpha)
    } else {
        theme.muted_foreground.alpha(alpha)
    };
    p.text(hint_font, (text_x, card.y + 36.5), &short_hint, hint_col);

    paint_notify_card_controls(p, frame, blue);
}

fn paint_notify_card_controls(p: &mut Painter<'_>, frame: &CardPaintFrame, blue: Color) {
    let theme = *p.theme();
    let card = frame.card;
    let alpha = frame.alpha;

    // Right side: cobalt primary action button (`进入画面` / `手机小窗`), optional mute, and `×`.
    let action_fill = if frame.hovering_action {
        Color::hex(0x2144DD)
    } else {
        blue
    };
    p.rounded(frame.action_rect, 8.0, action_fill.alpha(alpha));
    let action_icon = if frame.peer_is_mobile {
        IconName::Smartphone
    } else {
        IconName::Monitor
    };
    paint_pill_content(
        p,
        frame.action_rect,
        action_icon,
        frame.action_label,
        Font::ui(11.5).bold(),
        Color::hex(0xFFFFFF).alpha(alpha),
    );

    if let Some(mute_rect) = frame.mute_rect {
        if frame.hovering_mute {
            p.rounded(mute_rect, 6.0, theme.muted.alpha(alpha));
        }
        p.icon(
            IconName::BellOff,
            Rect::new(mute_rect.x + 5.5, mute_rect.y + 5.5, 13.0, 13.0),
            if frame.hovering_mute {
                theme.foreground.alpha(alpha)
            } else {
                theme.muted_foreground.alpha(0.65 * alpha)
            },
        );
    }

    if frame.hovering_close {
        p.rounded(frame.close_rect, 6.0, theme.muted.alpha(alpha));
    }
    p.icon(
        IconName::Close,
        Rect::new(
            frame.close_rect.x + 5.5,
            frame.close_rect.y + 5.5,
            13.0,
            13.0,
        ),
        if frame.hovering_close {
            theme.foreground.alpha(alpha)
        } else {
            theme.muted_foreground.alpha(alpha)
        },
    );

    // Subtle 2px auto-dismiss countdown bar along the bottom edge of the card.
    let track = Rect::new(card.x + 14.0, card.y + card.h - 3.0, card.w - 28.0, 2.0);
    p.rounded(track, 1.0, theme.muted.alpha(0.75 * alpha));
    let fill_w = (track.w * frame.remaining_fraction).max(0.0);
    if fill_w >= 1.0 {
        p.rounded(
            Rect::new(track.x, track.y, fill_w, track.h),
            1.0,
            blue.alpha(0.42 * alpha),
        );
    }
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
    p.icon(
        icon,
        Rect::new(start_x, cy - icon_sz * 0.5, icon_sz, icon_sz),
        color,
    );
    p.text(font, (start_x + icon_sz + gap, cy - 6.5), label, color);
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, Platform};

    fn sample_event(
        nid: &str,
        peer_id: &str,
        peer_is_mobile: bool,
        app_id: &str,
        app_name: &str,
        unread_count: Option<u32>,
        summary: Option<&str>,
    ) -> NotifyHudEvent {
        NotifyHudEvent {
            notification_id: nid.to_owned(),
            peer_id: peer_id.to_owned(),
            peer_name: peer_id.to_owned(),
            peer_is_mobile,
            app_id: app_id.to_owned(),
            app_name: app_name.to_owned(),
            summary: summary.map(str::to_owned),
            unread_count,
        }
    }

    fn test_snapshot_with_peers() -> AppSnapshot {
        let make_dev = |id: &str, platform: Platform, role: DeviceRole| {
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                platform,
                role,
                DisplaySpec::from_diagonal_inches(1920, 1080, 15.6, 1.0),
                DeviceCapabilities::desktop_full(),
            )
        };
        let local = make_dev("MacBook", Platform::MacOs, DeviceRole::Control);
        let win = crate::state::test_hub_peer(
            make_dev("Studio-Win", Platform::Windows, DeviceRole::Control),
            "FP-WIN",
            345.0,
            0.0,
            true,
        );
        let phone = crate::state::test_hub_peer(
            make_dev("Pixel-9", Platform::Android, DeviceRole::Control),
            "FP-PHONE",
            -100.0,
            0.0,
            true,
        );
        let pocket = crate::state::test_hub_peer(
            make_dev("iPhone-Pocket", Platform::Ios, DeviceRole::Pocket),
            "FP-POCKET",
            -200.0,
            0.0,
            true,
        );
        AppSnapshot {
            local_device: Some(local),
            active_focus: "MacBook".to_owned(),
            connected_peers: vec![win, phone, pocket],
            personal_devices: vec![
                unbezel_runtime::personal::PersonalDevice {
                    name: "Studio-Win".to_owned(),
                    fingerprint: "FP-WIN".to_owned(),
                    platform: Platform::Windows,
                    paused: false,
                },
                unbezel_runtime::personal::PersonalDevice {
                    name: "Pixel-9".to_owned(),
                    fingerprint: "FP-PHONE".to_owned(),
                    platform: Platform::Android,
                    paused: false,
                },
                unbezel_runtime::personal::PersonalDevice {
                    name: "iPhone-Pocket".to_owned(),
                    fingerprint: "FP-POCKET".to_owned(),
                    platform: Platform::Ios,
                    paused: false,
                },
            ],
            ..AppSnapshot::default()
        }
    }

    #[test]
    fn formats_single_line_hints_and_never_renders_multiline_bodies() {
        assert_eq!(format_notification_hint(None, Some(3)), "3 条新消息");
        assert_eq!(format_notification_hint(None, Some(120)), "99+ 条新消息");
        assert_eq!(format_notification_hint(None, Some(0)), "有新消息");
        assert_eq!(format_notification_hint(None, None), "有新消息");
        assert_eq!(
            format_notification_hint(Some("构建完成\n秘密正文第二行\n第三行"), Some(1)),
            "构建完成"
        );
        assert_eq!(
            format_notification_hint(Some("   \n  \t "), Some(2)),
            "2 条新消息"
        );
        // Strip Unicode bidi overrides, BOM, and line/paragraph separators (defense-in-depth).
        assert_eq!(
            sanitize_single_line("\u{202E}evil\u{200F}Mac\u{2066}\u{FEFF}\u{2028}line2", 48),
            "evilMac"
        );
    }

    #[test]
    fn places_in_primary_top_right_and_offsets_below_active_otp_hud() {
        let primary = MonitorRects {
            work_area: Rect::new(0.0, 28.0, 1440.0, 820.0),
        };
        let (x1, y1, w1, h1) = resolve_notify_hud_geometry(1, false, &[primary], None);
        assert_eq!(w1, HUD_WIN_W);
        assert_eq!(h1, stack_window_height(1));
        assert_eq!(x1 + SHADOW_PAD, 1440.0 - CARD_W - TOP_RIGHT_MARGIN);
        assert_eq!(y1 + SHADOW_PAD, 28.0 + TOP_RIGHT_MARGIN);

        // When OTP HUD occupies primary top-right, notification stack shifts cleanly below it.
        let (x2, y2, _, h2) = resolve_notify_hud_geometry(2, true, &[primary], None);
        assert_eq!(x2, x1);
        assert_eq!(
            y2 + SHADOW_PAD,
            28.0 + TOP_RIGHT_MARGIN + TOP_RIGHT_CLEARANCE_Y
        );
        assert_eq!(h2, stack_window_height(2));
        assert!(h2 > h1);
    }

    #[test]
    fn coalesces_same_peer_and_app_in_place_and_caps_at_three_cards() {
        let mut state = NotifyHudState::default();
        let t0 = Instant::now();

        state.push_at(
            sample_event(
                "n1",
                "Pixel-9",
                true,
                "com.tencent.mm",
                "微信",
                Some(1),
                None,
            ),
            t0,
        );
        state.push_at(
            sample_event(
                "n2",
                "Studio-Win",
                false,
                "slack.exe",
                "Slack",
                Some(2),
                None,
            ),
            t0 + Duration::from_secs(1),
        );
        assert_eq!(state.items.len(), 2);
        // Simulate elapsed time and exiting state on WeChat card.
        state.items[1].active_elapsed = Duration::from_secs(5);
        state.items[1].exit_started_at = Some(t0 + Duration::from_secs(5));

        // Coalesce same (peer_id, app_id) case-insensitively in place without duplicating or reordering.
        state.push_at(
            sample_event(
                "n3",
                "Pixel-9",
                true,
                "COM.TENCENT.MM",
                "微信",
                Some(4),
                Some("4 条未读"),
            ),
            t0 + Duration::from_secs(2),
        );
        assert_eq!(state.items.len(), 2);
        assert_eq!(state.items[0].app_name, "Slack");
        assert_eq!(state.items[1].app_name, "微信");
        assert_eq!(state.items[1].notification_id, "n3");
        assert_eq!(state.items[1].unread_count, Some(4));
        assert_eq!(state.items[1].summary.as_deref(), Some("4 条未读"));
        assert_eq!(state.items[1].active_elapsed, Duration::ZERO);
        assert!(state.items[1].exit_started_at.is_none());

        // 3rd and 4th distinct alerts: capped strictly at 3 (oldest evicted from bottom).
        state.push_at(
            sample_event(
                "n4",
                "Studio-Win",
                false,
                "code.exe",
                "VS Code",
                None,
                Some("编译完成"),
            ),
            t0 + Duration::from_secs(3),
        );
        state.push_at(
            sample_event(
                "n5",
                "Pixel-9",
                true,
                "com.apple.mail",
                "邮件",
                Some(1),
                None,
            ),
            t0 + Duration::from_secs(4),
        );
        assert_eq!(state.items.len(), MAX_VISIBLE_CARDS);
        let ids: Vec<&str> = state
            .items
            .iter()
            .map(|i| i.notification_id.as_str())
            .collect();
        assert_eq!(ids, vec!["n5", "n4", "n2"]);
    }

    #[test]
    fn dismiss_helpers_remove_by_id_by_app_and_by_peer() {
        let mut state = NotifyHudState::default();
        let t0 = Instant::now();
        state.push_at(
            sample_event(
                "a1",
                "Pixel-9",
                true,
                "com.tencent.mm",
                "微信",
                Some(1),
                None,
            ),
            t0,
        );
        state.push_at(
            sample_event("a2", "Pixel-9", true, "com.slack", "Slack", Some(2), None),
            t0,
        );
        state.push_at(
            sample_event(
                "b1",
                "Studio-Win",
                false,
                "com.slack",
                "Slack",
                Some(3),
                None,
            ),
            t0,
        );

        assert!(state.dismiss_by_id("Pixel-9", "a1"));
        assert!(!state.dismiss_by_id("Pixel-9", "a1"));
        assert_eq!(state.items.len(), 2);

        // Peer-scoped dismiss_by_app removes only Pixel-9's Slack card.
        assert_eq!(state.dismiss_by_app("Pixel-9", "COM.SLACK"), 1);
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].peer_id, "Studio-Win");

        assert_eq!(state.dismiss_all_from_peer("Studio-Win"), 1);
        assert!(state.is_empty());
    }

    #[test]
    fn hover_pauses_six_second_countdown_and_resumes_cleanly() {
        let mut state = NotifyHudState::default();
        let t0 = Instant::now();
        state.push_at(
            sample_event(
                "n1",
                "Pixel-9",
                true,
                "com.tencent.mm",
                "微信",
                Some(2),
                None,
            ),
            t0,
        );
        let item = &mut state.items[0];
        assert_eq!(item.ttl, DEFAULT_NOTIFY_TTL);

        // 3s elapsed -> ~50% remaining, not exiting.
        let (_, exit1, rem1) = advance_item_timer(item, t0 + Duration::from_secs(3), false);
        assert_eq!(exit1, 0.0);
        assert!((rem1 - 0.5).abs() < 0.01);

        // Hovering for 10s must pause countdown completely.
        let (_, exit2, rem2) = advance_item_timer(item, t0 + Duration::from_secs(13), true);
        assert_eq!(exit2, 0.0);
        assert!((rem2 - rem1).abs() < 1e-4);

        // Unhover and wait 3.5s -> finishes remaining 3s TTL and enters exit animation.
        let (_, _, rem3) = advance_item_timer(item, t0 + Duration::from_millis(16_500), false);
        assert_eq!(rem3, 0.0);
        assert!(item.exit_started_at.is_some());
    }

    #[test]
    fn suppression_rules_cover_receive_toggle_muted_apps_focus_and_active_viewers() {
        let mut snap = test_snapshot_with_peers();
        let mut cfg = AppConfig::default();

        // Allowed by default for another personal peer.
        assert!(!should_suppress_peer_notification(
            &snap,
            "Pixel-9",
            "com.tencent.mm",
            &[],
            &cfg,
        ));

        // Suppressed when receive toggle is disabled.
        cfg.cross_device_notify_receive = false;
        assert!(should_suppress_peer_notification(
            &snap,
            "Pixel-9",
            "com.tencent.mm",
            &[],
            &cfg,
        ));
        cfg.cross_device_notify_receive = true;

        // Suppressed when app_id is muted (case-insensitive).
        cfg.mute_notify_app("com.tencent.mm");
        assert!(should_suppress_peer_notification(
            &snap,
            "Pixel-9",
            "COM.TENCENT.MM",
            &[],
            &cfg,
        ));
        assert!(!should_suppress_peer_notification(
            &snap,
            "Pixel-9",
            "com.slack",
            &[],
            &cfg,
        ));

        // Suppressed when active_focus is already on that peer.
        snap.active_focus = "Pixel-9".to_owned();
        assert!(should_suppress_peer_notification(
            &snap,
            "Pixel-9",
            "com.slack",
            &[],
            &cfg,
        ));
        snap.active_focus = "MacBook".to_owned();

        // Suppressed when user is actively viewing that peer in remote viewer / slide / phone drawer.
        let viewing = vec!["Pixel-9".to_owned()];
        assert!(should_suppress_peer_notification(
            &snap,
            "Pixel-9",
            "com.slack",
            &viewing,
            &cfg,
        ));
        // Another peer NOT being viewed is still allowed.
        assert!(!should_suppress_peer_notification(
            &snap,
            "Studio-Win",
            "slack.exe",
            &viewing,
            &cfg,
        ));

        // Suppressed for self (local device) and empty peer_id.
        assert!(should_suppress_peer_notification(
            &snap,
            "MacBook",
            "com.slack",
            &[],
            &cfg,
        ));
        assert!(should_suppress_peer_notification(
            &snap,
            "",
            "com.slack",
            &[],
            &cfg,
        ));

        // AppSnapshot implements NotifyPrefsView identically.
        snap.cross_device_notify_muted_apps = vec!["com.slack".to_owned()];
        assert!(should_suppress_peer_notification(
            &snap,
            "Studio-Win",
            "com.slack",
            &[],
            &snap,
        ));
    }

    #[test]
    fn debug_redacts_summary_and_primary_action_labels_match_platform() {
        let mut state = NotifyHudState::default();
        let t0 = Instant::now();
        state.push_at(
            sample_event(
                "n1",
                "Pixel-9",
                true,
                "com.tencent.mm",
                "微信",
                Some(3),
                Some("private-hint-token"),
            ),
            t0,
        );
        state.push_at(
            sample_event("n2", "Studio-Win", false, "slack.exe", "Slack", None, None),
            t0,
        );
        let dbg = format!("{state:?}");
        assert!(!dbg.contains("private-hint-token"));
        assert!(dbg.contains("[REDACTED]"));
        assert_eq!(state.items[0].primary_action_label(), "进入画面");
        assert_eq!(state.items[1].primary_action_label(), "手机小窗");
    }

    struct HudTestApp {
        snap: AppSnapshot,
        state: NotifyHudState,
        now: Instant,
        commands: Vec<UiCommand>,
        close_hud: bool,
    }

    impl cpui::App for HudTestApp {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            render_notify_hud_at(
                ui,
                &self.snap,
                &mut self.state,
                false,
                self.now,
                &mut self.commands,
                &mut self.close_hud,
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn clicking_primary_mute_and_close_buttons_emits_expected_commands_and_dismisses() {
        let snap = test_snapshot_with_peers();
        let mut state = NotifyHudState::default();
        let t0 = Instant::now();
        state.push_at(
            sample_event(
                "n1",
                "Pixel-9",
                true,
                "com.tencent.mm",
                "微信",
                Some(2),
                None,
            ),
            t0,
        );
        state.push_at(
            sample_event(
                "n2",
                "Studio-Win",
                false,
                "slack.exe",
                "Slack",
                Some(1),
                None,
            ),
            t0,
        );
        // Pocket phone peer uses standalone window fallback (`as_window = true`).
        state.push_at(
            sample_event(
                "n3",
                "iPhone-Pocket",
                true,
                "com.apple.MobileSMS",
                "信息",
                Some(1),
                None,
            ),
            t0,
        );

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let win_h = stack_window_height(3);
        let mut surf = cpui::Offscreen::new(HUD_WIN_W, win_h, 1.0).unwrap();
        let mut app = HudTestApp {
            snap,
            state,
            now: t0 + Duration::from_secs(1),
            commands: Vec::new(),
            close_hud: false,
        };
        let click_at = |ctx: &mut cpui::Context,
                        surf: &mut cpui::Offscreen,
                        app: &mut HudTestApp,
                        pos: (f32, f32)| {
            for down in [false, true, false, false] {
                ctx.input.pointer = Some(pos);
                ctx.input.pressed = down && !ctx.input.down;
                ctx.input.released = !down && ctx.input.down;
                ctx.input.down = down;
                ctx.frame(surf, app);
            }
        };

        // 1. Click primary button on top card (`iPhone-Pocket`, Pocket role -> as_window: true).
        let card0 = card_rect_at(HUD_WIN_W, 0, 0.0);
        let act0 = action_button_rect(card0, true);
        click_at(
            &mut ctx,
            &mut surf,
            &mut app,
            (act0.x + act0.w * 0.5, act0.y + act0.h * 0.5),
        );
        assert!(!app.close_hud);
        assert_eq!(app.state.items.len(), 2);
        assert!(matches!(
            app.commands.as_slice(),
            [UiCommand::EnterRemoteWorkspace {
                device_id,
                fingerprint: Some(fp),
                as_window: true
            }] if device_id == "iPhone-Pocket" && fp == "FP-POCKET"
        ));

        // 2. Click primary button on new top card (`Studio-Win`, Control role -> as_window: false).
        app.commands.clear();
        click_at(
            &mut ctx,
            &mut surf,
            &mut app,
            (act0.x + act0.w * 0.5, act0.y + act0.h * 0.5),
        );
        assert!(!app.close_hud);
        assert_eq!(app.state.items.len(), 1);
        assert!(matches!(
            app.commands.as_slice(),
            [UiCommand::EnterRemoteWorkspace {
                device_id,
                fingerprint: Some(fp),
                as_window: false
            }] if device_id == "Studio-Win" && fp == "FP-WIN"
        ));

        // 3. Click mute button on last card (`Pixel-9` / `com.tencent.mm`) -> emits Mute + closes HUD.
        app.commands.clear();
        let mute0 = mute_button_rect(card0, true).unwrap();
        click_at(
            &mut ctx,
            &mut surf,
            &mut app,
            (mute0.x + mute0.w * 0.5, mute0.y + mute0.h * 0.5),
        );
        assert!(app.close_hud);
        assert!(app.state.is_empty());
        assert!(matches!(
            app.commands.as_slice(),
            [UiCommand::MuteCrossDeviceNotifyApp { app_id }] if app_id == "com.tencent.mm"
        ));
    }

    #[test]
    fn partial_expiry_paints_remaining_cards_in_same_frame_without_blank_flicker() {
        let snap = test_snapshot_with_peers();
        let mut state = NotifyHudState::default();
        let t0 = Instant::now();
        state.push_at(
            sample_event(
                "keep",
                "Pixel-9",
                true,
                "com.tencent.mm",
                "微信",
                Some(2),
                None,
            ),
            t0,
        );
        state.push_at(
            sample_event(
                "expire",
                "Studio-Win",
                false,
                "slack.exe",
                "Slack",
                Some(1),
                None,
            ),
            t0,
        );
        // Top card ("expire") has finished its exit animation while bottom card ("keep") is fresh.
        state.items[0].active_elapsed = DEFAULT_NOTIFY_TTL;
        state.items[0].exit_started_at = Some(t0);
        let now = t0 + Duration::from_secs(1);

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let win_h = stack_window_height(2);
        let mut surf = cpui::Offscreen::new(HUD_WIN_W, win_h, 1.0).unwrap();
        let mut app = HudTestApp {
            snap,
            state,
            now,
            commands: Vec::new(),
            close_hud: false,
        };
        ctx.frame(&mut surf, &mut app);

        assert!(!app.close_hud);
        assert_eq!(app.state.items.len(), 1);
        assert_eq!(app.state.items[0].notification_id, "keep");
        // Verify the remaining card actually painted non-transparent pixels in this very frame.
        let img = surf.snapshot();
        assert!(
            img.pixels.as_chunks::<4>().0.iter().any(|px| px[3] > 200),
            "remaining card must paint in the same frame after sibling expiry"
        );
    }
}
