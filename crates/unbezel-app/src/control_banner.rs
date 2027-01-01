//! Controlled-side floating remote-control status banner & inline main-window notice.
//!
//! Design goals (aligned with `DESIGN.md`):
//! - Whenever a remote peer is streaming or controlling this host, a light-theme `rounded(14)`
//!   non-focus-stealing pill sits cleanly at top-center of the primary display work area.
//! - Clearly names the remote peer and mode (`正在远程控制此设备` vs `正在查看此屏幕`, plus `含音频`),
//!   and offers an unmistakable one-click `断开控制` button (plus compact collapse toggle).

use cpui::{Color, IconName, Options, Rect, Sizing, Ui, Window};
use unbezel_proto::DisplaySpec;
use unbezel_runtime::HostControlStatus;

use crate::backend::UiCommand;
use crate::state::AppSnapshot;
use crate::{a_card_shadow, brand_ink, brand_wash, render_section_badge};

const BANNER_EXPANDED_W: f32 = 460.0;
const BANNER_COLLAPSED_W: f32 = 164.0;
const BANNER_H: f32 = 48.0;
const BANNER_EXTRA_H: f32 = 22.0;
const BANNER_PAD: f32 = 8.0;
const TOP_MARGIN: f32 = 10.0;

pub(crate) const DISPLAY_ADAPTED_HINT: &str = "已临时适配主控屏尺寸，断开后自动还原";
pub(crate) const PRIVACY_CURTAIN_ACTIVE_HINT: &str =
    "隐私黑屏已开启 · 连续按 Esc × 3 退出隐私模式";
pub(crate) const PRIVACY_CURTAIN_DISMISSED_HINT: &str = "已通过 Esc × 3 退出隐私黑屏";

pub(crate) fn control_banner_window() -> Window {
    Window::named("unbezel_control_banner")
}

/// UI state for the controlled-side top-center floating pill banner.
#[derive(Debug, Default)]
pub(crate) struct ControlBannerState {
    pub(crate) collapsed: bool,
    pub(crate) placed: bool,
    pub(crate) placed_size: Option<(f32, f32)>,
}

impl ControlBannerState {
    pub(crate) fn reset(&mut self) {
        self.collapsed = false;
        self.placed = false;
        self.placed_size = None;
    }
}

/// Computes the top-center origin of the floating controlled-side banner on the primary display.
pub(crate) fn resolve_banner_origin(
    work_area: Option<Rect>,
    fallback_display: Option<DisplaySpec>,
    win_w: f32,
) -> (f32, f32) {
    let area = work_area.unwrap_or_else(|| {
        let w = fallback_display.map_or(1440.0, |d| f32::from(d.pixel_width.min(u32::from(u16::MAX)) as u16));
        let h = fallback_display.map_or(900.0, |d| f32::from(d.pixel_height.min(u32::from(u16::MAX)) as u16));
        let top_inset = if cfg!(target_os = "macos") { 28.0 } else { 0.0 };
        Rect::new(0.0, top_inset, w.max(640.0), (h - top_inset).max(400.0))
    });
    let x = (area.x + (area.w - win_w) * 0.5).max(area.x + 8.0);
    let y = area.y + TOP_MARGIN;
    (x, y)
}

/// Window creation options for the non-focusing floating controlled-side banner.
pub(crate) fn control_banner_window_options(snap: &AppSnapshot, collapsed: bool) -> Options {
    let has_sub_notice = format_host_control_sub_notice(snap).is_some();
    let (win_w, win_h) = compute_control_banner_window_size(collapsed, has_sub_notice);
    let display = snap.local_device.as_ref().map(|d| d.display);
    let (x, y) = resolve_banner_origin(None, display, win_w);
    crate::desktop_window("Unbezel 远程控制状态")
        .size(win_w, win_h)
        .position(x, y)
        .always_on_top(true)
        .decorations(false)
        .transparent(true)
        .resizable(false)
        .focused(false)
        .skip_taskbar(true)
}

pub(crate) fn compute_control_banner_window_size(collapsed: bool, has_sub_notice: bool) -> (f32, f32) {
    let target_w = if collapsed {
        BANNER_COLLAPSED_W
    } else {
        BANNER_EXPANDED_W
    };
    let target_h = if !collapsed && has_sub_notice {
        BANNER_H + BANNER_EXTRA_H
    } else {
        BANNER_H
    };
    (target_w + BANNER_PAD * 2.0, target_h + BANNER_PAD * 2.0)
}

/// Formats the human-readable controlled-side status summary shown in both the floating banner
/// and the main window notice.
pub(crate) fn format_host_control_summary(status: &HostControlStatus) -> String {
    let action = if status.input_active {
        "正在远程控制此设备"
    } else {
        "正在查看此屏幕"
    };
    if status.audio_streaming {
        format!("「{}」{action} · 含音频", status.peer_name)
    } else {
        format!("「{}」{action}", status.peer_name)
    }
}

/// Formats optional controlled-side secondary notice (adaptive resolution and/or privacy curtain).
pub(crate) fn format_host_control_sub_notice(snap: &AppSnapshot) -> Option<String> {
    let mut parts: Vec<&'static str> = Vec::new();
    if snap.local_display_adapted {
        parts.push(DISPLAY_ADAPTED_HINT);
    }
    if snap.local_privacy_curtain.curtain_active {
        parts.push(PRIVACY_CURTAIN_ACTIVE_HINT);
    } else if snap.local_privacy_curtain.locally_dismissed {
        parts.push(PRIVACY_CURTAIN_DISMISSED_HINT);
    } else if snap.local_privacy_curtain.lock_on_disconnect_armed
        || snap.lock_on_remote_disconnect
    {
        parts.push("断开远控后将自动锁屏");
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Renders the borderless top-center floating controlled-side banner window.
#[allow(clippy::too_many_lines)]
pub(crate) fn render_control_banner_window(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    state: &mut ControlBannerState,
    commands: &mut Vec<UiCommand>,
    close_banner: &mut bool,
) {
    let Some(status) = snap.controlled_by.as_ref() else {
        state.reset();
        *close_banner = true;
        return;
    };

    let sub_notice = format_host_control_sub_notice(snap);
    let target_w = if state.collapsed {
        BANNER_COLLAPSED_W
    } else {
        BANNER_EXPANDED_W
    };
    let target_h = if !state.collapsed && sub_notice.is_some() {
        BANNER_H + BANNER_EXTRA_H
    } else {
        BANNER_H
    };
    let (win_w, win_h) = compute_control_banner_window_size(state.collapsed, sub_notice.is_some());
    let size_changed = state
        .placed_size
        .is_none_or(|(pw, ph)| (pw - win_w).abs() > 0.5 || (ph - win_h).abs() > 0.5);
    if !state.placed || size_changed {
        let primary_wa = ui.monitors().first().map(|m| m.work_area);
        let display = snap.local_device.as_ref().map(|d| d.display);
        let (x, y) = resolve_banner_origin(primary_wa, display, win_w);
        ui.set_window_size(win_w, win_h);
        ui.set_window_position(x, y);
        state.placed = true;
        state.placed_size = Some((win_w, win_h));
    }

    let theme = ui.theme();
    let dot_color = if status.input_active {
        Color::hex(0x10B981)
    } else {
        brand_ink(&theme)
    };
    let summary = format_host_control_summary(status);

    ui.column()
        .w_fill()
        .h_fill()
        .p(BANNER_PAD)
        .items_center()
        .justify_center()
        .children(|ui| {
            ui.column()
                .w(target_w)
                .h(target_h)
                .px(12)
                .py(if !state.collapsed && sub_notice.is_some() { 6 } else { 0 })
                .gap(2)
                .rounded(14)
                .bg(theme.surface.alpha(0.98))
                .border(1, theme.border_strong)
                .shadow(12, 3, a_card_shadow())
                .justify_center()
                .children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        // Live indicator badge
                        ui.row()
                            .w(8)
                            .h(8)
                            .rounded(4)
                            .bg(dot_color)
                            .children(|_| {});

                        if state.collapsed {
                            let expand = ui
                                .button("远控中")
                                .ghost()
                                .small()
                                .tooltip(&summary);
                            if expand.clicked() {
                                state.collapsed = false;
                                state.placed = false;
                            }
                            ui.spacer();
                            if ui
                                .button("断开")
                                .danger()
                                .small()
                                .tooltip("立即断开远程查看与控制")
                                .clicked()
                            {
                                commands.push(UiCommand::DisconnectRemoteController {
                                    peer_id: Some(status.peer_id.clone()),
                                });
                            }
                        } else {
                            ui.text(&summary)
                                .text_sm()
                                .font_semibold()
                                .w(Sizing::FILL)
                                .truncate()
                                .tooltip(&summary);

                            if ui
                                .button("收起")
                                .ghost()
                                .small()
                                .tooltip("折叠为紧凑状态胶囊")
                                .clicked()
                            {
                                state.collapsed = true;
                                state.placed = false;
                            }

                            if ui
                                .button("断开控制")
                                .danger()
                                .small()
                                .tooltip("立即停止对端查看画面并收回全部输入权限")
                                .clicked()
                            {
                                commands.push(UiCommand::DisconnectRemoteController {
                                    peer_id: Some(status.peer_id.clone()),
                                });
                            }
                        }
                    });
                    if !state.collapsed
                        && let Some(ref notice) = sub_notice
                    {
                        ui.text(notice)
                            .text_size(11.5)
                            .text_color(brand_ink(&theme))
                            .w_fill()
                            .truncate()
                            .tooltip(notice);
                    }
                });
        });
}

/// Renders an inline controlled-side status banner inside the main desktop window's global banner
/// area (`DESIGN.md`: `rounded(14)` light surface card with semantic icon badge).
pub(crate) fn render_inline_host_control_banner(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    status: &HostControlStatus,
    commands: &mut Vec<UiCommand>,
) {
    let theme = ui.theme();
    let summary = format_host_control_summary(status);
    let sub_notice = format_host_control_sub_notice(snap);
    let badge_bg = if status.input_active {
        Color::hex(0xECFDF5)
    } else {
        brand_wash(&theme)
    };
    let badge_fg = if status.input_active {
        Color::hex(0x059669)
    } else {
        brand_ink(&theme)
    };

    ui.row().w_fill().px(20).pt(10).children(|ui| {
        ui.row()
            .w_fill()
            .px(14)
            .py(10)
            .gap(10)
            .rounded(14)
            .bg(theme.surface)
            .border(1, badge_fg.alpha(0.35))
            .shadow(12, 3, a_card_shadow())
            .items_center()
            .justify_between()
            .children(|ui| {
                render_section_badge(ui, IconName::Monitor, badge_bg, badge_fg);
                ui.column().w(Sizing::FILL).gap(2).children(|ui| {
                    ui.text(&summary).text_sm().font_semibold().truncate();
                    let detail = sub_notice.as_deref().unwrap_or(
                        "可随时点击右侧按钮立即中断画面传输并释放所有输入。",
                    );
                    ui.text(detail)
                        .text_sm()
                        .muted()
                        .truncate()
                        .tooltip(detail);
                });
                if ui
                    .button("断开控制")
                    .danger()
                    .small()
                    .tooltip("立即停止对端查看画面并收回全部输入权限")
                    .clicked()
                {
                    commands.push(UiCommand::DisconnectRemoteController {
                        peer_id: Some(status.peer_id.clone()),
                    });
                }
            });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_control_banner_renders_in_bounds_and_emits_disconnect() {
        struct BannerApp {
            snap: AppSnapshot,
            state: ControlBannerState,
            commands: Vec<UiCommand>,
            closed: bool,
        }
        impl cpui::App for BannerApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                render_control_banner_window(
                    ui,
                    &self.snap,
                    &mut self.state,
                    &mut self.commands,
                    &mut self.closed,
                );
            }
        }

        let status = HostControlStatus {
            peer_id: "mac-ctrl".to_owned(),
            peer_name: "小丁 MacBook Pro".to_owned(),
            streaming: true,
            input_active: true,
            audio_streaming: true,
            all_viewer_ids: vec!["mac-ctrl".to_owned()],
        };
        assert_eq!(
            format_host_control_summary(&status),
            "「小丁 MacBook Pro」正在远程控制此设备 · 含音频"
        );

        let snap = AppSnapshot {
            controlled_by: Some(status),
            ..AppSnapshot::default()
        };

        let win_w = BANNER_EXPANDED_W + BANNER_PAD * 2.0;
        let win_h = BANNER_H + BANNER_PAD * 2.0;
        let mut app = BannerApp {
            snap,
            state: ControlBannerState::default(),
            commands: Vec::new(),
            closed: false,
        };
        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(win_w, win_h, 1.0).unwrap();
        for _ in 0..2 {
            ctx.frame(&mut surface, &mut app);
        }
        assert!(!app.closed);

        let nodes = ctx.accessibility().nodes;
        let disc = nodes
            .iter()
            .find(|(_, n)| n.label() == Some("断开控制"))
            .and_then(|(_, n)| n.bounds())
            .expect("missing 断开控制 button");
        assert!(disc.x0 >= 0.0 && disc.x1 <= f64::from(win_w) + 0.5);
        assert!(disc.y0 >= 0.0 && disc.y1 <= f64::from(win_h) + 0.5);

        // Clicking "断开控制" emits DisconnectRemoteController for the exact controlling peer.
        let cx = disc.x0.midpoint(disc.x1) as f32;
        let cy = disc.y0.midpoint(disc.y1) as f32;
        for down in [false, true, false, false] {
            ctx.input.pointer = Some((cx, cy));
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
        }
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::DisconnectRemoteController {
                peer_id: Some(id)
            } if id == "mac-ctrl"
        )));

        // Clearing `controlled_by` signals banner window close cleanly.
        app.snap.controlled_by = None;
        ctx.frame(&mut surface, &mut app);
        assert!(app.closed);
    }

    #[test]
    fn controlled_banner_surfaces_adaptive_display_and_privacy_curtain_notices() {
        let mut snap = AppSnapshot::default();
        assert_eq!(format_host_control_sub_notice(&snap), None);

        snap.local_display_adapted = true;
        assert_eq!(
            format_host_control_sub_notice(&snap).as_deref(),
            Some(DISPLAY_ADAPTED_HINT)
        );
        assert_eq!(DISPLAY_ADAPTED_HINT, "已临时适配主控屏尺寸，断开后自动还原");

        snap.local_privacy_curtain.curtain_active = true;
        let combined = format_host_control_sub_notice(&snap).unwrap();
        assert!(combined.contains("隐私黑屏已开启"));
        assert!(combined.contains("Esc × 3"));
        assert!(combined.contains(DISPLAY_ADAPTED_HINT));

        snap.local_privacy_curtain.curtain_active = false;
        snap.local_privacy_curtain.locally_dismissed = true;
        snap.local_display_adapted = false;
        let dismissed = format_host_control_sub_notice(&snap).unwrap();
        assert!(dismissed.contains("Esc × 3"));
    }

    #[test]
    fn control_banner_dynamically_resizes_after_initial_placement_when_sub_notice_toggles() {
        struct BannerApp {
            snap: AppSnapshot,
            state: ControlBannerState,
            commands: Vec<UiCommand>,
            closed: bool,
        }
        impl cpui::App for BannerApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                render_control_banner_window(
                    ui,
                    &self.snap,
                    &mut self.state,
                    &mut self.commands,
                    &mut self.closed,
                );
            }
        }

        let snap = AppSnapshot {
            controlled_by: Some(HostControlStatus {
                peer_id: "mac-ctrl".to_owned(),
                peer_name: "MacBook Pro".to_owned(),
                streaming: true,
                input_active: true,
                audio_streaming: false,
                all_viewer_ids: vec!["mac-ctrl".to_owned()],
            }),
            ..AppSnapshot::default()
        };
        let mut app = BannerApp {
            snap,
            state: ControlBannerState::default(),
            commands: Vec::new(),
            closed: false,
        };
        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(500.0, 120.0, 1.0).unwrap();

        // Initial placement without sub-notice.
        ctx.frame(&mut surface, &mut app);
        assert!(app.state.placed);
        let base_size = compute_control_banner_window_size(false, false);
        assert_eq!(app.state.placed_size, Some(base_size));

        // Sub-notice appears mid-session after `placed == true` -> window height expands cleanly!
        app.snap.local_display_adapted = true;
        ctx.frame(&mut surface, &mut app);
        let expanded_size = compute_control_banner_window_size(false, true);
        assert!(expanded_size.1 > base_size.1);
        assert_eq!(app.state.placed_size, Some(expanded_size));

        // Sub-notice disappears -> shrinks back to base height.
        app.snap.local_display_adapted = false;
        ctx.frame(&mut surface, &mut app);
        assert_eq!(app.state.placed_size, Some(base_size));
    }
}
