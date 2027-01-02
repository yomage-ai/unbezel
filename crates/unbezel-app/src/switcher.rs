//! Global Space Switcher (`全局工作区切换器`, triggered by `Option/Alt + Space`, tray, or header).
//!
//! Design goals (aligned with `DESIGN.md` & board post #7):
//! - Lightweight light-themed frosted floating window (`600 px` wide, adaptive height <= `480 px`,
//!   `rounded(16)`, `#FFFFFF` ~92% surface, `1 px #E5E9F0` border, zero dark-mode regression).
//! - Lists local + all online / WAN-reachable / asleep-wakeable personal workspace devices with
//!   optional last-frame thumbnail previews, compact status badges, and path tooltips.
//! - Keyboard contract: arrow keys move selection, `Enter` enters full-screen slide-in (phone drawer
//!   for phones), `Shift + Enter` opens standalone window, `Tab` switches physical KB/mouse focus
//!   (falling back gracefully to slide-in when not physical-capable), `Esc` closes cleanly.
//! - Supports OS file drag-and-drop directly onto any device card (`松手发给 设备名`) with strict
//!   target-identity pinning.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use cpui::{
    Bitmap, Color, CursorIcon, IconName, Key, Options, Rect, Sizing, Theme, Ui, Window,
};
use unbezel_proto::{DisplaySpec, Platform};

use crate::backend::UiCommand;
use crate::config::WorkspaceModePref;
use crate::remote_viewer::is_phone_platform;
use crate::state::{AppSnapshot, FileRecipient, platform_enum_label};
use crate::{a_card_shadow, brand_ink, brand_wash, desk::focus_ink, device_icon};

const SWITCHER_W: f32 = 616.0;
const SWITCHER_MAX_H: f32 = 476.0;
const SWITCHER_PAD: f32 = 12.0;
const CARD_COLS: usize = 3;

pub(crate) const SWITCHER_SEARCH_PLACEHOLDER: &str = "搜索工作空间设备…";
pub(crate) const SWITCHER_BOTTOM_HINT: &str =
    "Enter 全屏滑入 · Shift + Enter 独立窗口 · Tab 键鼠直达 · Esc 关闭";

pub(crate) fn switcher_window() -> Window {
    Window::named("unbezel_space_switcher")
}

/// Entry representing one selectable device card inside the Global Space Switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SwitcherEntry {
    pub(crate) id: String,
    pub(crate) display_name: String,
    pub(crate) fingerprint: String,
    pub(crate) platform: Platform,
    pub(crate) is_local: bool,
    pub(crate) connected: bool,
    pub(crate) reachable: bool,
    pub(crate) screen_off: bool,
    pub(crate) physical_capable: bool,
    pub(crate) focused: bool,
    pub(crate) viewing: bool,
    pub(crate) status_badge: &'static str,
    pub(crate) path_tooltip: String,
}

impl SwitcherEntry {
    pub(crate) fn is_actionable(&self) -> bool {
        self.is_local || self.connected || self.reachable
    }
}

/// Action emitted by `render_space_switcher_window` for `main.rs` orchestration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SwitcherAction {
    FocusLocal,
    SlideEnter {
        device_id: String,
        fingerprint: Option<String>,
    },
    OpenWindow {
        device_id: String,
        fingerprint: Option<String>,
    },
    PhysicalFocusOrSlide {
        device_id: String,
        fingerprint: Option<String>,
        physical_ok: bool,
    },
    DropFiles {
        recipient: FileRecipient,
        paths: Vec<String>,
    },
    ToggleWorkspaceMode(WorkspaceModePref),
    Close,
}

/// Mutable UI state for the floating Global Space Switcher overlay.
#[derive(Debug, Default)]
pub(crate) struct SpaceSwitcherState {
    pub(crate) open: bool,
    pub(crate) just_opened: bool,
    pub(crate) placed: bool,
    pub(crate) placed_size: Option<(f32, f32)>,
    pub(crate) saw_window_focus: bool,
    pub(crate) query: String,
    pub(crate) selected_index: usize,
    pub(crate) hovered_drop_target: Option<FileRecipient>,
    pub(crate) thumbnails: HashMap<String, Bitmap>,
    pub(crate) thumbnail_updated_at: HashMap<String, Instant>,
}

impl SpaceSwitcherState {
    pub(crate) fn open_fresh(&mut self) {
        self.open = true;
        self.just_opened = true;
        self.placed = false;
        self.placed_size = None;
        self.saw_window_focus = false;
        self.query.clear();
        self.selected_index = 0;
        self.hovered_drop_target = None;
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
        self.just_opened = false;
        self.placed = false;
        self.placed_size = None;
        self.saw_window_focus = false;
        self.query.clear();
        self.hovered_drop_target = None;
    }

    pub(crate) fn thumbnail_needs_refresh(&self, device_id: &str, min_interval: Duration) -> bool {
        if device_id.trim().is_empty() {
            return false;
        }
        self.thumbnail_updated_at
            .get(device_id)
            .is_none_or(|at| at.elapsed() >= min_interval)
    }

    pub(crate) fn record_thumbnail(&mut self, device_id: &str, bitmap: Bitmap) {
        if device_id.trim().is_empty() {
            return;
        }
        if self.thumbnails.len() >= 16
            && !self.thumbnails.contains_key(device_id)
            && let Some(oldest) = self.thumbnails.keys().next().cloned()
        {
            self.thumbnails.remove(&oldest);
            self.thumbnail_updated_at.remove(&oldest);
        }
        self.thumbnails.insert(device_id.to_owned(), bitmap);
        self.thumbnail_updated_at
            .insert(device_id.to_owned(), Instant::now());
    }
}

/// Computes centered origin on the primary display work area for the Space Switcher overlay.
pub(crate) fn resolve_switcher_origin(
    work_area: Option<Rect>,
    fallback_display: Option<DisplaySpec>,
    win_w: f32,
    win_h: f32,
) -> (f32, f32) {
    let area = work_area.unwrap_or_else(|| {
        let w = fallback_display
            .map_or(1440.0, |d| f32::from(d.pixel_width.min(u32::from(u16::MAX)) as u16));
        let h = fallback_display
            .map_or(900.0, |d| f32::from(d.pixel_height.min(u32::from(u16::MAX)) as u16));
        Rect::new(0.0, 28.0, w.max(800.0), (h - 28.0).max(520.0))
    });
    let x = (area.x + (area.w - win_w) * 0.5).max(area.x + 12.0);
    let y = (area.y + (area.h - win_h) * 0.34).max(area.y + 36.0);
    (x.round(), y.round())
}

pub(crate) fn switcher_window_options(snap: &AppSnapshot) -> Options {
    let win_w = SWITCHER_W + SWITCHER_PAD * 2.0;
    let win_h = SWITCHER_MAX_H + SWITCHER_PAD * 2.0;
    let display = snap.local_device.as_ref().map(|d| d.display);
    let (x, y) = resolve_switcher_origin(None, display, win_w, win_h);
    crate::desktop_window("全局工作区切换器")
        .size(win_w, win_h)
        .position(x, y)
        .always_on_top(true)
        .decorations(false)
        .transparent(true)
        .resizable(false)
        .focused(true)
        .skip_taskbar(true)
}

/// Builds the ordered, filtered list of workspace devices shown inside the Global Space Switcher.
#[cfg(test)]
pub(crate) fn build_switcher_entries(
    snap: &AppSnapshot,
    active_remote_id: Option<&str>,
    query: &str,
) -> Vec<SwitcherEntry> {
    let ids: Vec<String> = active_remote_id.into_iter().map(str::to_owned).collect();
    build_switcher_entries_for_active(snap, &ids, query)
}

/// Multi-viewport-aware builder marking every concurrently viewed remote peer as `画面中 / 小窗中`.
#[allow(clippy::too_many_lines)]
pub(crate) fn build_switcher_entries_for_active(
    snap: &AppSnapshot,
    active_remote_ids: &[String],
    query: &str,
) -> Vec<SwitcherEntry> {
    let q = query.trim().to_ascii_lowercase();
    let mut entries: Vec<SwitcherEntry> = Vec::new();

    // 1. Local device always appears first.
    if let Some(ref local) = snap.local_device {
        let id = local.id.as_str().to_owned();
        entries.push(SwitcherEntry {
            display_name: id.clone(),
            id: id.clone(),
            fingerprint: snap.fingerprint.clone(),
            platform: local.platform,
            is_local: true,
            connected: true,
            reachable: true,
            screen_off: false,
            physical_capable: true,
            focused: snap.active_focus == id || snap.active_focus.is_empty(),
            viewing: false,
            status_badge: if snap.active_focus == id || snap.active_focus.is_empty() {
                "键鼠在此"
            } else {
                "本机"
            },
            path_tooltip: "本机桌面".to_owned(),
        });
    }

    // 2. Reachable (LAN online + WAN reachable) personal workspace peers.
    let mut seen_fps: Vec<String> = Vec::new();
    for peer in snap.screen_peers() {
        if !peer.connected && !peer.reachable {
            continue;
        }
        let id = peer.device.id.as_str().to_owned();
        let fp_lower = peer.fingerprint.trim().to_ascii_lowercase();
        seen_fps.push(fp_lower);
        let viewing = active_remote_ids.iter().any(|active| active == id.as_str());
        let focused = snap.active_focus == id;
        let is_phone = is_phone_platform(peer.device.platform);
        let status_badge = if viewing {
            if is_phone { "小窗中" } else { "画面中" }
        } else if focused {
            "键鼠在此"
        } else if peer.screen_off {
            "已息屏 · 可唤醒"
        } else if !peer.connected && peer.reachable {
            "跨网待机"
        } else {
            "在线"
        };
        entries.push(SwitcherEntry {
            display_name: id.clone(),
            id,
            fingerprint: peer.fingerprint.clone(),
            platform: peer.device.platform,
            is_local: false,
            connected: peer.connected,
            reachable: peer.connected || peer.reachable,
            screen_off: peer.screen_off,
            physical_capable: !snap.is_portable_mode()
                && peer.connected
                && peer.physical_capable
                && (!peer.connection_path.is_wan()
                    || snap.is_explicit_physical_peer(peer.device.id.as_str())),
            focused,
            viewing,
            status_badge,
            path_tooltip: AppSnapshot::peer_path_tooltip(peer),
        });
    }

    // 3. Any WAN-reachable personal members not yet mirrored in `connected_peers`, plus offline
    //    members only when searching (so default view stays clean and immediately actionable).
    for member in &snap.personal_devices {
        if member.paused {
            continue;
        }
        let fp_lower = member.fingerprint.trim().to_ascii_lowercase();
        if seen_fps.iter().any(|s| s.eq_ignore_ascii_case(&fp_lower)) {
            continue;
        }
        let wan_reachable = snap
            .wan_peer_state(&member.fingerprint)
            .is_some_and(|w| matches!(w.status.as_str(), "reachable" | "connecting"));
        if !wan_reachable && q.is_empty() {
            continue;
        }
        entries.push(SwitcherEntry {
            id: member.name.clone(),
            display_name: member.name.clone(),
            fingerprint: member.fingerprint.clone(),
            platform: member.platform,
            is_local: false,
            connected: false,
            reachable: wan_reachable,
            screen_off: false,
            physical_capable: false,
            focused: false,
            viewing: false,
            status_badge: if wan_reachable { "跨网待机" } else { "离线" },
            path_tooltip: if wan_reachable {
                "跨网待机 · 按需接通".to_owned()
            } else {
                "当前离线".to_owned()
            },
        });
    }

    if !q.is_empty() {
        entries.retain(|e| {
            e.id.to_ascii_lowercase().contains(&q)
                || e.display_name.to_ascii_lowercase().contains(&q)
                || platform_enum_label(Some(e.platform))
                    .to_ascii_lowercase()
                    .contains(&q)
                || e.status_badge.to_ascii_lowercase().contains(&q)
        });
    }

    entries
}

fn action_for_entry(entry: &SwitcherEntry, shift_enter: bool, tab_focus: bool) -> Option<SwitcherAction> {
    if !entry.is_actionable() {
        return None;
    }
    if entry.is_local {
        return Some(SwitcherAction::FocusLocal);
    }
    let fp = (!entry.fingerprint.trim().is_empty()).then(|| entry.fingerprint.clone());
    if shift_enter {
        Some(SwitcherAction::OpenWindow {
            device_id: entry.id.clone(),
            fingerprint: fp,
        })
    } else if tab_focus {
        Some(SwitcherAction::PhysicalFocusOrSlide {
            device_id: entry.id.clone(),
            fingerprint: fp,
            physical_ok: entry.physical_capable && !entry.screen_off,
        })
    } else {
        Some(SwitcherAction::SlideEnter {
            device_id: entry.id.clone(),
            fingerprint: fp,
        })
    }
}

/// Renders the floating light-themed frosted Global Space Switcher window.
#[cfg(test)]
pub(crate) fn render_space_switcher_window(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    active_remote_id: Option<&str>,
    state: &mut SpaceSwitcherState,
    commands: &mut Vec<UiCommand>,
) -> Option<SwitcherAction> {
    let ids: Vec<String> = active_remote_id.into_iter().map(str::to_owned).collect();
    render_space_switcher_window_for_active(ui, snap, &ids, state, commands)
}

/// Renders the Global Space Switcher marking all concurrently viewed remote peers.
#[allow(clippy::too_many_lines)]
pub(crate) fn render_space_switcher_window_for_active(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    active_remote_ids: &[String],
    state: &mut SpaceSwitcherState,
    _commands: &mut Vec<UiCommand>,
) -> Option<SwitcherAction> {
    if !state.open {
        return None;
    }

    // Dismiss cleanly when the user clicks outside and the floating switcher loses OS focus
    // (guarded by `saw_window_focus` so initial activation never prematurely closes, and skipped
    // while OS files are being dragged over the cards).
    if ui.window_focused() {
        state.saw_window_focus = true;
    } else if state.saw_window_focus && !ui.files_hovering() && ui.dropped_files().is_empty() {
        state.close();
        return Some(SwitcherAction::Close);
    }

    let entries = build_switcher_entries_for_active(snap, active_remote_ids, &state.query);
    if entries.is_empty() {
        state.selected_index = 0;
    } else if state.selected_index >= entries.len() {
        state.selected_index = entries.len() - 1;
    }

    // Place window on primary monitor work area and dynamically resize whenever row count changes
    // (e.g. search expands offline devices or narrows results) so bottom cards never clip.
    let rows = entries.len().div_ceil(CARD_COLS).max(1);
    let desired_card_h = (rows as f32 * 134.0 + 132.0).clamp(240.0, SWITCHER_MAX_H);
    let win_w = SWITCHER_W + SWITCHER_PAD * 2.0;
    let win_h = desired_card_h + SWITCHER_PAD * 2.0;
    let size_changed = state
        .placed_size
        .is_none_or(|(pw, ph)| (pw - win_w).abs() > 0.5 || (ph - win_h).abs() > 0.5);
    if !state.placed {
        let primary_wa = ui.monitors().first().map(|m| m.work_area);
        let display = snap.local_device.as_ref().map(|d| d.display);
        let (x, y) = resolve_switcher_origin(
            primary_wa,
            display,
            win_w,
            SWITCHER_MAX_H + SWITCHER_PAD * 2.0,
        );
        ui.set_window_size(win_w, win_h);
        ui.set_window_position(x, y);
        state.placed = true;
        state.placed_size = Some((win_w, win_h));
    } else if size_changed {
        ui.set_window_size(win_w, win_h);
        state.placed_size = Some((win_w, win_h));
    }

    // Keyboard contract: Esc closes cleanly, Arrows navigate grid, Tab/Enter/Shift+Enter activate.
    // Read raw `ui.input().keys` so Spotlight-style navigation works while the search input is focused.
    let raw_keys = &ui.input().keys;
    if raw_keys.contains(&Key::Escape) {
        state.close();
        return Some(SwitcherAction::Close);
    }
    if !entries.is_empty() {
        let query_empty = state.query.is_empty();
        if query_empty && raw_keys.contains(&Key::Right) {
            state.selected_index = (state.selected_index + 1) % entries.len();
        } else if query_empty && raw_keys.contains(&Key::Left) {
            state.selected_index = if state.selected_index == 0 {
                entries.len() - 1
            } else {
                state.selected_index - 1
            };
        } else if raw_keys.contains(&Key::Down) {
            state.selected_index = (state.selected_index + CARD_COLS).min(entries.len() - 1);
        } else if raw_keys.contains(&Key::Up) {
            state.selected_index = state.selected_index.saturating_sub(CARD_COLS);
        } else if raw_keys.contains(&Key::Tab) {
            if let Some(entry) = entries.get(state.selected_index)
                && let Some(action) = action_for_entry(entry, false, true)
            {
                state.close();
                return Some(action);
            }
        } else if raw_keys.contains(&Key::Enter) {
            let shift = ui.input().shift;
            if let Some(entry) = entries.get(state.selected_index)
                && let Some(action) = action_for_entry(entry, shift, false)
            {
                state.close();
                return Some(action);
            }
        }
    }

    let files_hovering = ui.files_hovering();
    let dropped_files: Vec<String> = ui
        .dropped_files()
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    let pointer = ui.pointer();
    let prev_drop_target = state.hovered_drop_target.take();

    let theme = ui.theme();
    let ink = brand_ink(&theme);
    let wash = brand_wash(&theme);
    let mut emitted_action: Option<SwitcherAction> = None;
    let mut card_rects: Vec<(Rect, &SwitcherEntry)> = Vec::new();

    ui.column()
        .w_fill()
        .h_fill()
        .p(SWITCHER_PAD)
        .items_center()
        .justify_center()
        .children(|ui| {
            ui.column()
                .w(SWITCHER_W)
                .h(desired_card_h)
                .rounded(16)
                .bg(Color::hex(0xFFFFFF).alpha(0.94))
                .border(1, Color::hex(0xE5E9F0))
                .shadow(24, 8, a_card_shadow())
                .overflow_hidden()
                .children(|ui| {
                    // Top search bar (44px) + compact Desk/Portable mode pill
                    ui.row()
                        .w_fill()
                        .h(52)
                        .px(14)
                        .gap(10)
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::Search)
                                .size(16)
                                .text_color(theme.muted_foreground);
                            let input_resp = ui
                                .text_input(&mut state.query)
                                .placeholder(SWITCHER_SEARCH_PLACEHOLDER)
                                .w(Sizing::FILL)
                                .small()
                                .response();
                            if state.just_opened {
                                ui.focus(&input_resp);
                                state.just_opened = false;
                            }
                            if input_resp.submitted()
                                && let Some(entry) = entries.get(state.selected_index)
                                && let Some(action) =
                                    action_for_entry(entry, ui.input().shift, false)
                            {
                                emitted_action = Some(action);
                            }

                            let is_portable = snap.is_portable_mode();
                            let mode_label = snap.workspace_mode.label_zh();
                            let mut mode_clicked = false;
                            if is_portable {
                                ui.with_theme(
                                    Theme {
                                        secondary: wash,
                                        secondary_foreground: ink,
                                        foreground: ink,
                                        ..theme
                                    },
                                    |ui| {
                                        mode_clicked = ui
                                            .button(mode_label)
                                            .small()
                                            .tooltip("点击切换同桌态 / 随身态")
                                            .clicked();
                                    },
                                );
                            } else {
                                mode_clicked = ui
                                    .button(mode_label)
                                    .outline()
                                    .small()
                                    .tooltip("点击切换同桌态 / 随身态")
                                    .clicked();
                            }
                            if mode_clicked {
                                emitted_action = Some(SwitcherAction::ToggleWorkspaceMode(
                                    snap.workspace_mode.toggled(),
                                ));
                            }

                            if ui
                                .button("关闭切换器")
                                .icon(IconName::Close)
                                .icon_only()
                                .ghost()
                                .small()
                                .tooltip("关闭 (Esc)")
                                .clicked()
                            {
                                emitted_action = Some(SwitcherAction::Close);
                            }
                        });

                    ui.separator();

                    // Device card grid
                    ui.scroll()
                        .w_fill()
                        .h(Sizing::FILL)
                        .px(14)
                        .py(12)
                        .children(|ui| {
                            if entries.is_empty() {
                                ui.column()
                                    .w_fill()
                                    .py(36)
                                    .gap(6)
                                    .items_center()
                                    .children(|ui| {
                                        ui.icon(IconName::Monitor)
                                            .size(28)
                                            .text_color(theme.muted_foreground);
                                        ui.text("没有匹配的工作空间设备")
                                            .text_sm()
                                            .muted();
                                    });
                            } else {
                                ui.column().w_fill().gap(10).children(|ui| {
                                    for (row_idx, chunk) in entries.chunks(CARD_COLS).enumerate() {
                                        ui.row().w_fill().gap(10).children(|ui| {
                                            for (col_idx, entry) in chunk.iter().enumerate() {
                                                let idx = row_idx * CARD_COLS + col_idx;
                                                let is_selected = idx == state.selected_index;
                                                let is_drop_hover = files_hovering
                                                    && prev_drop_target
                                                        .as_ref()
                                                        .is_some_and(|r| r.id == entry.id);
                                                let card_bg = if is_drop_hover || is_selected {
                                                    wash
                                                } else if entry.is_actionable() {
                                                    theme.surface
                                                } else {
                                                    theme.background
                                                };
                                                let border_w =
                                                    if is_drop_hover || is_selected { 2 } else { 1 };
                                                let border_col = if is_drop_hover || is_selected {
                                                    ink
                                                } else {
                                                    theme.border
                                                };
                                                let thumb = state.thumbnails.get(&entry.id).cloned();

                                                let ((), resp) = ui
                                                    .column()
                                                    .w(Sizing::FILL)
                                                    .p(10)
                                                    .gap(8)
                                                    .rounded(12)
                                                    .bg(card_bg)
                                                    .border(border_w, border_col)
                                                    .children_with_response(|ui| {
                                                        // Last-frame thumbnail preview or clean silhouette
                                                        ui.row()
                                                            .w_fill()
                                                            .h(64)
                                                            .rounded(8)
                                                            .bg(Color::hex(0xF0F3F9))
                                                            .items_center()
                                                            .justify_center()
                                                            .overflow_hidden()
                                                            .children(|ui| {
                                                                if let Some(ref bmp) = thumb {
                                                                    ui.image(bmp).size(164, 64);
                                                                } else {
                                                                    ui.icon(device_icon(
                                                                        entry.platform,
                                                                    ))
                                                                    .size(26)
                                                                    .text_color(if is_selected {
                                                                        ink
                                                                    } else {
                                                                        theme.muted_foreground
                                                                    });
                                                                }
                                                            });

                                                        // Name + status badge (or drag-drop target badge)
                                                        ui.column().w_fill().gap(3).children(|ui| {
                                                            ui.row()
                                                                .w_fill()
                                                                .gap(6)
                                                                .items_center()
                                                                .children(|ui| {
                                                                    ui.text(&entry.display_name)
                                                                        .text_sm()
                                                                        .font_semibold()
                                                                        .w(Sizing::FILL)
                                                                        .truncate()
                                                                        .tooltip(format!(
                                                                            "{} · {}",
                                                                            entry.display_name,
                                                                            entry.path_tooltip
                                                                        ));
                                                                });
                                                            if is_drop_hover && !entry.is_local {
                                                                ui.text(format!(
                                                                    "松手发给 {}",
                                                                    entry.display_name
                                                                ))
                                                                .text_sm()
                                                                .font_semibold()
                                                                .text_color(ink)
                                                                .truncate();
                                                            } else {
                                                                let badge_col = if entry.focused {
                                                                    focus_ink(&theme)
                                                                } else if entry.viewing {
                                                                    ink
                                                                } else {
                                                                    theme.muted_foreground
                                                                };
                                                                ui.text(entry.status_badge)
                                                                    .text_sm()
                                                                    .text_color(badge_col)
                                                                    .truncate();
                                                            }
                                                        });
                                                    });

                                                card_rects.push((resp.rect(), entry));

                                                if resp.hovered() && entry.is_actionable() {
                                                    ui.set_cursor(CursorIcon::Pointer);
                                                }
                                                if resp.clicked() {
                                                    state.selected_index = idx;
                                                    if let Some(action) = action_for_entry(
                                                        entry,
                                                        ui.input().shift,
                                                        false,
                                                    ) {
                                                        emitted_action = Some(action);
                                                    }
                                                }
                                            }
                                            // Keep incomplete final row aligned neatly in 3-column grid
                                            for _ in chunk.len()..CARD_COLS {
                                                ui.column().w(Sizing::FILL).children(|_| {});
                                            }
                                        });
                                    }
                                });
                            }
                        });

                    ui.separator();

                    // Bottom keyboard-contract hint bar (12px)
                    ui.row()
                        .w_fill()
                        .h(34)
                        .px(14)
                        .bg(theme.background)
                        .items_center()
                        .justify_between()
                        .children(|ui| {
                            ui.text(SWITCHER_BOTTOM_HINT)
                                .text_size(12.0)
                                .muted()
                                .truncate();
                        });
                });
        });

    // Resolve OS file drag-and-drop onto cards with strict target-identity pinning.
    if files_hovering || !dropped_files.is_empty() {
        let hit_recipient = pointer.and_then(|(px, py)| {
            card_rects
                .iter()
                .find(|(r, e)| !e.is_local && e.is_actionable() && r.contains(px, py))
                .and_then(|(_, e)| {
                    snap.file_recipient(&e.id).or_else(|| {
                        (!e.fingerprint.is_empty()).then(|| FileRecipient {
                            id: e.id.clone(),
                            fingerprint: e.fingerprint.clone(),
                        })
                    })
                })
        });
        if dropped_files.is_empty() {
            state.hovered_drop_target = hit_recipient;
        } else {
            // Require identity stability across hover->drop when a prior hover target was captured.
            let pinned_ok = match (&prev_drop_target, &hit_recipient) {
                (Some(prev), Some(cur)) => prev == cur,
                (None, Some(_)) => true,
                _ => false,
            };
            if pinned_ok && let Some(recipient) = hit_recipient {
                state.close();
                return Some(SwitcherAction::DropFiles {
                    recipient,
                    paths: dropped_files,
                });
            }
        }
    }

    if let Some(action) = emitted_action {
        if !matches!(action, SwitcherAction::ToggleWorkspaceMode(_)) {
            state.close();
        }
        return Some(action);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};
    use unbezel_runtime::personal::PersonalDevice;

    fn sample_snapshot() -> AppSnapshot {
        let mk_dev = |id: &str, platform: Platform| {
            DeviceInfo::new(
                DeviceId::new(id),
                id,
                platform,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1920, 1080, 15.6, 1.0),
                DeviceCapabilities::desktop_full(),
            )
        };
        let mut wan_peer = crate::state::test_hub_peer(
            mk_dev("Office-Mac", Platform::MacOs),
            "bb".repeat(32),
            -350.0,
            0.0,
            false,
        );
        wan_peer.reachable = true;
        wan_peer.physical_capable = false;
        wan_peer.can_demote_to_physical = false;

        let mut lan_peer = crate::state::test_hub_peer(
            mk_dev("Studio-Win", Platform::Windows),
            "aa".repeat(32),
            350.0,
            0.0,
            true,
        );
        lan_peer.rtt_ms = 1.2;

        let mut asleep_phone = crate::state::test_hub_peer(
            mk_dev("Pixel-Phone", Platform::Android),
            "cc".repeat(32),
            0.0,
            220.0,
            true,
        );
        asleep_phone.screen_off = true;

        AppSnapshot {
            local_device: Some(mk_dev("MacBook", Platform::MacOs)),
            active_focus: "MacBook".to_owned(),
            personal_joined: true,
            personal_devices: vec![
                PersonalDevice {
                    name: "Studio-Win".to_owned(),
                    fingerprint: "aa".repeat(32),
                    platform: Platform::Windows,
                    paused: false,
                },
                PersonalDevice {
                    name: "Office-Mac".to_owned(),
                    fingerprint: "bb".repeat(32),
                    platform: Platform::MacOs,
                    paused: false,
                },
                PersonalDevice {
                    name: "Pixel-Phone".to_owned(),
                    fingerprint: "cc".repeat(32),
                    platform: Platform::Android,
                    paused: false,
                },
            ],
            connected_peers: vec![lan_peer, wan_peer, asleep_phone],
            ..Default::default()
        }
    }

    #[test]
    fn switcher_lists_local_lan_wan_and_asleep_devices_and_filters_by_query() {
        let snap = sample_snapshot();
        let all = build_switcher_entries(&snap, None, "");
        assert_eq!(all.len(), 4);
        assert_eq!(all[0].id, "MacBook");
        assert!(all[0].is_local);
        assert_eq!(all[1].id, "Studio-Win");
        assert_eq!(all[1].status_badge, "在线");
        assert_eq!(all[2].id, "Office-Mac");
        assert_eq!(all[2].status_badge, "跨网待机");
        assert_eq!(all[3].id, "Pixel-Phone");
        assert_eq!(all[3].status_badge, "已息屏 · 可唤醒");

        let filtered = build_switcher_entries(&snap, None, "office");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "Office-Mac");
    }

    #[test]
    fn switcher_keyboard_navigation_and_enter_shift_enter_tab_esc_work() {
        struct SwitcherHarness {
            snap: AppSnapshot,
            state: SpaceSwitcherState,
            commands: Vec<UiCommand>,
            last_action: Option<SwitcherAction>,
        }
        impl cpui::App for SwitcherHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(act) = render_space_switcher_window(
                    ui,
                    &self.snap,
                    None,
                    &mut self.state,
                    &mut self.commands,
                ) {
                    self.last_action = Some(act);
                }
            }
        }

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(SWITCHER_W + 24.0, SWITCHER_MAX_H + 24.0, 1.0).unwrap();

        let mut app = SwitcherHarness {
            snap: sample_snapshot(),
            state: SpaceSwitcherState::default(),
            commands: Vec::new(),
            last_action: None,
        };
        app.state.open_fresh();
        ctx.frame(&mut surface, &mut app);
        assert_eq!(app.state.selected_index, 0);

        // ArrowRight moves selection from MacBook (0) -> Studio-Win (1)
        ctx.input.keys.push(Key::Right);
        ctx.frame(&mut surface, &mut app);
        ctx.input.keys.clear();
        assert_eq!(app.state.selected_index, 1);

        // Shift+Enter opens standalone window for Studio-Win
        ctx.input.shift = true;
        ctx.input.keys.push(Key::Enter);
        ctx.frame(&mut surface, &mut app);
        ctx.input.keys.clear();
        ctx.input.shift = false;
        assert!(matches!(
            app.last_action,
            Some(SwitcherAction::OpenWindow { ref device_id, .. }) if device_id == "Studio-Win"
        ));
        assert!(!app.state.open);

        // Reopen, move to Studio-Win (1), Tab triggers physical focus
        app.state.open_fresh();
        app.state.selected_index = 1;
        app.last_action = None;
        ctx.input.keys.push(Key::Tab);
        ctx.frame(&mut surface, &mut app);
        ctx.input.keys.clear();
        assert!(matches!(
            app.last_action,
            Some(SwitcherAction::PhysicalFocusOrSlide {
                ref device_id,
                physical_ok: true,
                ..
            }) if device_id == "Studio-Win"
        ));

        // Reopen, move to Office-Mac (2, WAN dormant), Enter triggers SlideEnter
        app.state.open_fresh();
        app.state.selected_index = 2;
        app.last_action = None;
        ctx.input.keys.push(Key::Enter);
        ctx.frame(&mut surface, &mut app);
        ctx.input.keys.clear();
        assert!(matches!(
            app.last_action,
            Some(SwitcherAction::SlideEnter { ref device_id, .. }) if device_id == "Office-Mac"
        ));

        // Reopen and press Esc -> closes cleanly
        app.state.open_fresh();
        app.last_action = None;
        ctx.input.keys.push(Key::Escape);
        ctx.frame(&mut surface, &mut app);
        ctx.input.keys.clear();
        assert_eq!(app.last_action, Some(SwitcherAction::Close));
        assert!(!app.state.open);
    }

    #[test]
    fn switcher_file_drop_pins_exact_card_and_never_falls_back() {
        let snap = sample_snapshot();
        // Ensure bottom hint and placeholder match DESIGN.md verbatim
        assert_eq!(SWITCHER_SEARCH_PLACEHOLDER, "搜索工作空间设备…");
        assert_eq!(
            SWITCHER_BOTTOM_HINT,
            "Enter 全屏滑入 · Shift + Enter 独立窗口 · Tab 键鼠直达 · Esc 关闭"
        );
        let entries = build_switcher_entries(&snap, None, "");
        let wan = entries.iter().find(|e| e.id == "Office-Mac").unwrap();
        assert_eq!(
            action_for_entry(wan, false, true),
            Some(SwitcherAction::PhysicalFocusOrSlide {
                device_id: "Office-Mac".to_owned(),
                fingerprint: Some("bb".repeat(32)),
                physical_ok: false,
            })
        );

        // When a connected WAN desktop peer is explicitly configured in `physical_screen_peers`,
        // `Tab` switches physical KB/mouse focus in Desk mode and falls back to slide in Portable.
        let mut desk_wan_snap = sample_snapshot();
        let office = desk_wan_snap
            .connected_peers
            .iter_mut()
            .find(|p| p.device.id.as_str() == "Office-Mac")
            .unwrap();
        office.connected = true;
        office.physical_capable = true;
        office.connection_path = unbezel_transport::ConnectionPath::Relay {
            udp_addr: "168.107.59.157:44780".parse().unwrap(),
            circuit_id: 12,
        };
        assert_eq!(
            action_for_entry(
                build_switcher_entries(&desk_wan_snap, None, "")
                    .iter()
                    .find(|e| e.id == "Office-Mac")
                    .unwrap(),
                false,
                true
            ),
            Some(SwitcherAction::PhysicalFocusOrSlide {
                device_id: "Office-Mac".to_owned(),
                fingerprint: Some("bb".repeat(32)),
                physical_ok: false,
            }),
            "unconfigured WAN desktop peer keeps safe slide fallback on Tab"
        );

        desk_wan_snap.physical_screen_peers = vec!["bb".repeat(32)];
        assert_eq!(
            action_for_entry(
                build_switcher_entries(&desk_wan_snap, None, "")
                    .iter()
                    .find(|e| e.id == "Office-Mac")
                    .unwrap(),
                false,
                true
            ),
            Some(SwitcherAction::PhysicalFocusOrSlide {
                device_id: "Office-Mac".to_owned(),
                fingerprint: Some("bb".repeat(32)),
                physical_ok: true,
            })
        );

        desk_wan_snap.workspace_mode = WorkspaceModePref::Portable;
        assert_eq!(
            action_for_entry(
                build_switcher_entries(&desk_wan_snap, None, "")
                    .iter()
                    .find(|e| e.id == "Office-Mac")
                    .unwrap(),
                false,
                true
            ),
            Some(SwitcherAction::PhysicalFocusOrSlide {
                device_id: "Office-Mac".to_owned(),
                fingerprint: Some("bb".repeat(32)),
                physical_ok: false,
            })
        );
    }

    #[test]
    fn switcher_dismisses_on_focus_loss_and_dynamically_resizes_rows_after_placement() {
        struct SwitcherHarness {
            snap: AppSnapshot,
            state: SpaceSwitcherState,
            commands: Vec<UiCommand>,
            last_action: Option<SwitcherAction>,
        }
        impl cpui::App for SwitcherHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(act) = render_space_switcher_window(
                    ui,
                    &self.snap,
                    None,
                    &mut self.state,
                    &mut self.commands,
                ) {
                    self.last_action = Some(act);
                }
            }
        }

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface =
            cpui::Offscreen::new(SWITCHER_W + 24.0, SWITCHER_MAX_H + 24.0, 1.0).unwrap();

        let mut snap = sample_snapshot();
        // Add offline members that appear when searching "offline", expanding row count!
        for idx in 1..=4 {
            snap.personal_devices.push(PersonalDevice {
                name: format!("Offline-Node-{idx}"),
                fingerprint: format!("{idx:02}").repeat(32),
                platform: Platform::Windows,
                paused: false,
            });
        }

        let mut app = SwitcherHarness {
            snap,
            state: SpaceSwitcherState::default(),
            commands: Vec::new(),
            last_action: None,
        };

        // 1. Opening before OS delivers Focused(true) must NOT prematurely close.
        ctx.set_window_focused(false);
        app.state.open_fresh();
        ctx.frame(&mut surface, &mut app);
        assert!(app.state.open);
        assert!(!app.state.saw_window_focus);

        // 2. Once OS focuses window, initial placement records 2-row height (4 entries).
        ctx.set_window_focused(true);
        ctx.frame(&mut surface, &mut app);
        assert!(app.state.saw_window_focus);
        let two_row_size = app.state.placed_size.expect("placed size recorded");

        // 3. Filtering down to 1 entry shrinks placed height dynamically after `placed == true`.
        app.state.query = "office".to_owned();
        ctx.frame(&mut surface, &mut app);
        let one_row_size = app.state.placed_size.expect("shrunk size recorded");
        assert!(one_row_size.1 < two_row_size.1);

        // 4. Searching "offline" expands back to 2 rows dynamically after `placed == true`.
        app.state.query = "offline".to_owned();
        ctx.frame(&mut surface, &mut app);
        let expanded_size = app.state.placed_size.expect("expanded size recorded");
        assert!(expanded_size.1 > one_row_size.1);

        // 5. Losing window focus (clicking outside) dismisses the Space Switcher cleanly.
        app.last_action = None;
        ctx.set_window_focused(false);
        ctx.frame(&mut surface, &mut app);
        assert_eq!(app.last_action, Some(SwitcherAction::Close));
        assert!(!app.state.open);
    }
}
