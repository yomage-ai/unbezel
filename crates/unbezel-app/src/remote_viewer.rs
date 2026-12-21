//! Dedicated independent Remote Screen Viewer window (Option 2 architecture).
//!
//! Decouples live remote screen viewing & interactive control from the main CPUI control center:
//! - Runs in its own top-level desktop window (`REMOTE_VIEWER_WINDOW`) so it can be resized,
//!   moved to another display, pinned always-on-top, or toggled fullscreen independently.
//! - Uses direct raw PNG bytes decoded into `cpui::Bitmap` (zero base64, zero `WebView`).
//! - Keeps a clean `FrameSurface` boundary so future hardware-decoded H.264/HEVC streams
//!   (macOS `AVSampleBufferDisplayLayer` / `CAMetalLayer`, Windows `DXGI SwapChain`) can plug
//!   into this dedicated window without coupling GPU dependencies into the main CPUI shell.

use std::time::{Duration, Instant};

use cpui::{Bitmap, Color, CursorIcon, IconName, Options, Sizing, Style, Theme, Ui, Window};

use crate::backend::{ScreenshotFrame, UiCommand, UiTarget};
use crate::state::{AppSnapshot, format_bytes};

pub(crate) fn viewer_window() -> Window {
    Window::named("unbezel_remote_screen")
}

pub(crate) fn viewer_window_options(target: Option<&UiTarget>, local_id: &str) -> Options {
    let title = match target {
        None => "Unbezel — 独立实时画面".to_owned(),
        Some(t) => format!("Unbezel 实时画面 — {}", t.display_label(local_id)),
    };
    crate::desktop_window(title)
        .size(1120, 720)
        .min_size(640, 420)
        .centered()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClickMode {
    Left,
    Double,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveRefreshRate {
    Manual,
    Fps2,
    Fps5,
    Fps10,
    Fps15,
}

impl LiveRefreshRate {
    pub(crate) const fn interval(self) -> Option<Duration> {
        match self {
            Self::Manual => None,
            Self::Fps2 => Some(Duration::from_millis(500)),
            Self::Fps5 => Some(Duration::from_millis(200)),
            Self::Fps10 => Some(Duration::from_millis(100)),
            Self::Fps15 => Some(Duration::from_millis(66)),
        }
    }

    pub(crate) const fn max_width(self) -> u32 {
        match self {
            Self::Manual | Self::Fps2 => 1600,
            Self::Fps5 => 1280,
            Self::Fps10 | Self::Fps15 => 1024,
        }
    }
}

/// Decoded remote frame held by the viewer window.
#[derive(Debug, Clone)]
pub(crate) struct DecodedRemoteFrame {
    pub(crate) target: UiTarget,
    pub(crate) bitmap: Bitmap,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) logical_width: u32,
    pub(crate) logical_height: u32,
    pub(crate) bytes_len: usize,
    pub(crate) received_at: Instant,
}

/// State for the dedicated Remote Screen Viewer window.
#[derive(Debug)]
pub(crate) struct RemoteViewerState {
    pub(crate) target: Option<UiTarget>,
    pub(crate) click_mode: ClickMode,
    pub(crate) refresh_rate: LiveRefreshRate,
    pub(crate) auto_refresh_after_action: bool,
    pub(crate) always_on_top: bool,
    pub(crate) fullscreen: bool,
    pub(crate) type_input: String,
    pub(crate) in_flight: bool,
    pub(crate) next_request_id: u64,
    pub(crate) active_request_id: u64,
    pub(crate) last_request_at: Option<Instant>,
    pub(crate) pending_action_refresh_at: Option<Instant>,
    pub(crate) last_frame: Option<DecodedRemoteFrame>,
    pub(crate) last_error: Option<String>,
    pub(crate) hover_coords: Option<(f32, f32)>,
    pub(crate) measured_fps: f32,
}

impl Default for RemoteViewerState {
    fn default() -> Self {
        Self {
            target: None,
            click_mode: ClickMode::Left,
            refresh_rate: LiveRefreshRate::Manual,
            auto_refresh_after_action: true,
            always_on_top: false,
            fullscreen: false,
            type_input: String::new(),
            in_flight: false,
            next_request_id: 1,
            active_request_id: 0,
            last_request_at: None,
            pending_action_refresh_at: None,
            last_frame: None,
            last_error: None,
            hover_coords: None,
            measured_fps: 0.0,
        }
    }
}

impl RemoteViewerState {
    pub(crate) fn clear_frame_state(&mut self) {
        self.in_flight = false;
        self.active_request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.last_frame = None;
        self.last_error = None;
        self.hover_coords = None;
        self.measured_fps = 0.0;
        self.pending_action_refresh_at = None;
    }

    pub(crate) fn select_target(&mut self, target: UiTarget) {
        if self.target.as_ref() != Some(&target) {
            self.target = Some(target);
            self.type_input.clear();
            self.clear_frame_state();
        }
    }

    pub(crate) fn sync_target_from_snapshot(&mut self, snap: &AppSnapshot) {
        let valid = match &self.target {
            Some(UiTarget::Local) => true,
            Some(UiTarget::Peer(id)) => snap
                .connected_peers
                .iter()
                .any(|p| p.connected && p.device.id.as_str() == id),
            None => false,
        };
        if !valid && self.target.take().is_some() {
            self.clear_frame_state();
            self.type_input.clear();
            self.refresh_rate = LiveRefreshRate::Manual;
        }
    }

    pub(crate) fn request_capture(&mut self, max_width: Option<u32>) -> Option<UiCommand> {
        let target = self.target.clone()?;
        if self.in_flight {
            return None;
        }
        let req_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.active_request_id = req_id;
        self.in_flight = true;
        self.last_request_at = Some(Instant::now());
        self.last_error = None;
        Some(UiCommand::CaptureScreen {
            target,
            max_width: max_width.or_else(|| Some(self.refresh_rate.max_width())),
            request_id: req_id,
        })
    }

    pub(crate) fn on_frame(&mut self, frame: ScreenshotFrame) {
        if self.target.as_ref() != Some(&frame.target) || frame.request_id != self.active_request_id
        {
            return;
        }
        self.in_flight = false;
        self.last_error = None;
        let now = Instant::now();
        if let Some(ref prev) = self.last_frame {
            let dt = now
                .saturating_duration_since(prev.received_at)
                .as_secs_f32();
            if dt > 0.005 && dt < 5.0 {
                let inst_fps = 1.0 / dt;
                self.measured_fps = if self.measured_fps <= 0.1 {
                    inst_fps
                } else {
                    self.measured_fps * 0.7 + inst_fps * 0.3
                };
            } else {
                self.measured_fps = 0.0;
            }
        }
        match Bitmap::from_png(&frame.png_bytes) {
            Ok(bitmap) => {
                self.last_frame = Some(DecodedRemoteFrame {
                    target: frame.target,
                    bitmap,
                    width: frame.width,
                    height: frame.height,
                    logical_width: frame.logical_width.max(1),
                    logical_height: frame.logical_height.max(1),
                    bytes_len: frame.png_bytes.len(),
                    received_at: now,
                });
            }
            Err(e) => {
                self.last_error = Some(format!("解码画面帧失败: {e}"));
            }
        }
    }

    pub(crate) fn on_capture_error(
        &mut self,
        target: Option<&UiTarget>,
        request_id: u64,
        err: String,
    ) {
        if target.is_some_and(|t| self.target.as_ref() != Some(t))
            || (request_id > 0 && request_id != self.active_request_id)
        {
            return;
        }
        self.in_flight = false;
        self.last_error = Some(err);
    }

    pub(crate) fn schedule_post_action_refresh(&mut self) {
        if self.auto_refresh_after_action && self.refresh_rate == LiveRefreshRate::Manual {
            self.pending_action_refresh_at = Some(Instant::now() + Duration::from_millis(260));
        }
    }

    pub(crate) fn poll_scheduled_capture(&mut self, ui: &mut Ui<'_>) -> Option<UiCommand> {
        let now = Instant::now();

        // Guard against stalled in-flight capture (> 5s)
        if self.in_flight
            && let Some(sent_at) = self.last_request_at
            && now.saturating_duration_since(sent_at) > Duration::from_secs(5)
        {
            self.in_flight = false;
        }

        if let Some(at) = self.pending_action_refresh_at {
            if now >= at {
                self.pending_action_refresh_at = None;
                return self.request_capture(None);
            }
            ui.request_repaint_after(at.saturating_duration_since(now));
        }

        if let Some(interval) = self.refresh_rate.interval() {
            if self.in_flight {
                ui.request_repaint_after(Duration::from_millis(50));
            } else {
                let due = self
                    .last_request_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= interval);
                if due {
                    ui.request_repaint_after(interval);
                    return self.request_capture(Some(self.refresh_rate.max_width()));
                }
                if let Some(last) = self.last_request_at {
                    let rem = interval.saturating_sub(now.saturating_duration_since(last));
                    ui.request_repaint_after(rem.max(Duration::from_millis(16)));
                }
            }
        }
        None
    }
}

/// Renders the dedicated independent Remote Screen Viewer window UI.
#[allow(clippy::too_many_lines)]
pub(crate) fn render_viewer_window(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    viewer: &mut RemoteViewerState,
    commands: &mut Vec<UiCommand>,
) {
    viewer.sync_target_from_snapshot(snap);
    if let Some(cmd) = viewer.poll_scheduled_capture(ui) {
        commands.push(cmd);
    }

    let title = match &viewer.target {
        None => "Unbezel — 独立实时画面".to_owned(),
        Some(t) => format!("Unbezel 实时画面 — {}", t.display_label(snap.local_id())),
    };
    ui.set_title(&title);

    let theme = ui.theme();
    let pill_theme = Theme {
        radius: 14.0,
        ..theme
    };
    let compact = ui.window_size().0 < 800.0;
    let mut targets = build_target_options(snap);
    if viewer.target.is_none() {
        targets.insert(0, (None, "请选择设备".into()));
    }
    let rate_options = [
        (LiveRefreshRate::Manual, "手动刷新"),
        (LiveRefreshRate::Fps2, "实时 2 fps"),
        (LiveRefreshRate::Fps5, "实时 5 fps"),
        (LiveRefreshRate::Fps10, "实时 10 fps"),
        (LiveRefreshRate::Fps15, "实时 15 fps"),
    ];

    ui.column()
        .w_fill()
        .h_fill()
        .bg(Color::hex(0x131722))
        .children(|ui| {
            // Clean A-scheme capsule toolbar floating over dark neutral screen showcase
            ui.row()
                .w_fill()
                .px(14)
                .py(10)
                .gap(8)
                .bg(theme.surface)
                .items_center()
                .children(|ui| {
                    ui.with_theme(pill_theme, |ui| {
                        if !compact {
                            ui.text("目标").text_sm().muted();
                        }
                        if ui
                            .select(&mut viewer.target, &targets)
                            .small()
                            .w(if compact { 160 } else { 184 })
                            .changed()
                        {
                            viewer.type_input.clear();
                            viewer.clear_frame_state();
                            if let Some(cmd) = viewer.request_capture(None) {
                                commands.push(cmd);
                            }
                        }

                        ui.segmented(&mut viewer.click_mode).small().children(|s| {
                            s.item(ClickMode::Left, "左键");
                            s.item(ClickMode::Double, "双击");
                            s.item(ClickMode::Right, "右键");
                        });

                        if ui
                            .select(&mut viewer.refresh_rate, &rate_options)
                            .small()
                            .w(if compact { 100 } else { 118 })
                            .changed()
                            && viewer.refresh_rate != LiveRefreshRate::Manual
                            && let Some(cmd) = viewer.request_capture(None)
                        {
                            commands.push(cmd);
                        }

                        if ui
                            .button(if viewer.in_flight {
                                "获取中…"
                            } else {
                                "刷新画面"
                            })
                            .primary()
                            .small()
                            .disabled(viewer.in_flight || viewer.target.is_none())
                            .clicked()
                            && let Some(cmd) = viewer.request_capture(None)
                        {
                            commands.push(cmd);
                        }

                        ui.spacer();

                        if ui.window_size().0 >= 1020.0
                            && let Some((hx, hy)) = viewer.hover_coords
                        {
                            ui.badge(format!("({hx:.0}, {hy:.0})")).primary();
                        }

                        if ui.window_size().0 >= 920.0
                            && let Some(ref frame) = viewer.last_frame
                        {
                            let meta = if viewer.measured_fps >= 0.8
                                && viewer.refresh_rate != LiveRefreshRate::Manual
                            {
                                format!(
                                    "{}×{} · {:.1} fps · {}",
                                    frame.width,
                                    frame.height,
                                    viewer.measured_fps,
                                    format_bytes(frame.bytes_len as u64)
                                )
                            } else {
                                format!(
                                    "{}×{} · {}",
                                    frame.width,
                                    frame.height,
                                    format_bytes(frame.bytes_len as u64)
                                )
                            };
                            ui.text(meta).text_sm().mono().muted().truncate();
                        }

                        let pin_label = if viewer.always_on_top {
                            "取消置顶"
                        } else {
                            "置顶"
                        };
                        let pin = ui
                            .button(pin_label)
                            .icon(IconName::Pin)
                            .icon_only()
                            .small()
                            .tooltip(pin_label);
                        let pin = if viewer.always_on_top {
                            pin.primary()
                        } else {
                            pin.ghost()
                        };
                        if pin.clicked() {
                            viewer.always_on_top = !viewer.always_on_top;
                            ui.set_always_on_top(viewer.always_on_top);
                        }

                        let (icon, label) = if viewer.fullscreen {
                            (IconName::Shrink, "退出全屏")
                        } else {
                            (IconName::Expand, "全屏")
                        };
                        if ui
                            .button(label)
                            .icon(icon)
                            .icon_only()
                            .ghost()
                            .small()
                            .tooltip(label)
                            .clicked()
                        {
                            viewer.fullscreen = !viewer.fullscreen;
                            ui.set_fullscreen(viewer.fullscreen);
                        }
                    });
                });

            ui.separator();

            // Interactive dark neutral showcase viewport so light remote displays stand out sharply
            let (win_w, win_h) = ui.window_size();
            let err_h = if viewer.last_error.is_some() { 44.0 } else { 0.0 };
            let viewport_w = (win_w - 28.0).max(240.0);
            let viewport_h = (win_h - 132.0 - err_h).max(140.0);

            ui.container(
                Style::column()
                    .w_fill()
                    .h(Sizing::FILL)
                    .p(14)
                    .items_center()
                    .justify_center(),
            )
            .children(|ui| {
                render_interactive_frame_surface(
                    ui, snap, viewer, viewport_w, viewport_h, commands,
                );
            });

            ui.separator();

            // Bottom quick text input & focus control capsule bar
            ui.row()
                .w_fill()
                .px(14)
                .py(10)
                .gap(8)
                .bg(theme.surface)
                .items_center()
                .children(|ui| {
                    ui.with_theme(pill_theme, |ui| {
                        let input_resp = ui
                            .text_input(&mut viewer.type_input)
                            .placeholder("输入文字，按 Enter 发送")
                            .w(Sizing::FILL)
                            .small()
                            .response();
                        let send_clicked = ui
                            .button("发送文本")
                            .primary()
                            .small()
                            .disabled(viewer.target.is_none())
                            .clicked();
                        if (input_resp.submitted() || send_clicked)
                            && !viewer.type_input.is_empty()
                            && let Some(target) = viewer.target.clone()
                        {
                            let text = std::mem::take(&mut viewer.type_input);
                            commands.push(UiCommand::RemoteType { target, text });
                            viewer.schedule_post_action_refresh();
                        }
                        ui.checkbox(&mut viewer.auto_refresh_after_action, "操作后刷新");
                        if ui.button("收回焦点").outline().small().clicked() {
                            commands.push(UiCommand::EmergencyEscape);
                        }
                    });
                });
        });
}

fn render_viewer_empty_stage(
    ui: &mut Ui<'_>,
    viewer: &mut RemoteViewerState,
    commands: &mut Vec<UiCommand>,
) {
    let stage_fg = Color::hex(0xF1F5F9);
    let stage_muted = Color::hex(0x94A3B8);
    ui.column()
        .p(28)
        .gap(10)
        .rounded(16)
        .bg(Color::hex(0x1C2232))
        .border(1, Color::hex(0x2D364D))
        .items_center()
        .children(|ui| {
            ui.icon(IconName::Monitor)
                .size(34)
                .text_color(Color::hex(0x6C8CFF));
            if viewer.target.is_none() {
                ui.text("选择要查看的设备")
                    .font_semibold()
                    .text_color(stage_fg);
                ui.text("在上方选择设备。尚未连接时，请先到「设备」添加电脑或手机。")
                    .text_sm()
                    .text_color(stage_muted);
                if ui.button("预览本机画面").primary().small().clicked() {
                    viewer.select_target(UiTarget::Local);
                    if let Some(cmd) = viewer.request_capture(None) {
                        commands.push(cmd);
                    }
                }
            } else {
                ui.text("查看实时画面")
                    .font_semibold()
                    .text_color(stage_fg);
                ui.text("点击「刷新画面」获取单帧，或选择帧率连续刷新。")
                    .text_sm()
                    .text_color(stage_muted);
            }
        });
    viewer.hover_coords = None;
}

fn render_interactive_frame_surface(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    viewer: &mut RemoteViewerState,
    max_w: f32,
    max_h: f32,
    commands: &mut Vec<UiCommand>,
) {
    if let Some(ref err) = viewer.last_error {
        ui.row()
            .w_fill()
            .px(12)
            .py(8)
            .gap(8)
            .rounded(10)
            .bg(Color::hex(0x3B151D))
            .border(1, Color::hex(0x7F1D1D))
            .items_center()
            .children(|ui| {
                ui.icon(IconName::Warning)
                    .size(16)
                    .text_color(Color::hex(0xFCA5A5));
                ui.text(err)
                    .text_sm()
                    .text_color(Color::hex(0xFEE2E2))
                    .aria_role(cpui::accesskit::Role::Alert)
                    .aria_label(err)
                    .w(Sizing::FILL)
                    .truncate();
            });
    }

    if viewer.target.is_none() || viewer.last_frame.is_none() {
        render_viewer_empty_stage(ui, viewer, commands);
        return;
    }
    let Some(frame) = viewer.last_frame.clone() else {
        return;
    };

    let (bw, bh) = frame.bitmap.size();
    let aspect = (bw.max(1) as f32) / (bh.max(1) as f32);
    let mut draw_w = max_w.max(120.0);
    let mut draw_h = draw_w / aspect;
    if draw_h > max_h.max(90.0) {
        draw_h = max_h.max(90.0);
        draw_w = draw_h * aspect;
    }

    let resp = ui
        .image(&frame.bitmap)
        .size(draw_w, draw_h)
        .alt(format!(
            "{} 远端实时画面",
            frame.target.display_label(snap.local_id())
        ))
        .response();

    let rect = resp.rect();
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Crosshair);
        if let Some((px, py)) = ui.pointer()
            && rect.w > 1.0
            && rect.h > 1.0
        {
            let nx = ((px - rect.x) / rect.w).clamp(0.0, 1.0);
            let ny = ((py - rect.y) / rect.h).clamp(0.0, 1.0);
            let lx = nx * (frame.logical_width as f32);
            let ly = ny * (frame.logical_height as f32);
            viewer.hover_coords = Some((lx, ly));

            if resp.secondary_clicked() {
                commands.push(UiCommand::RemoteClick {
                    target: frame.target.clone(),
                    x_px: lx,
                    y_px: ly,
                    button: Some("right".to_owned()),
                    count: Some(1),
                });
                viewer.schedule_post_action_refresh();
            } else if resp.clicked() {
                let (button, count) = match viewer.click_mode {
                    ClickMode::Left => ("left", 1),
                    ClickMode::Double => ("left", 2),
                    ClickMode::Right => ("right", 1),
                };
                commands.push(UiCommand::RemoteClick {
                    target: frame.target.clone(),
                    x_px: lx,
                    y_px: ly,
                    button: Some(button.to_owned()),
                    count: Some(count),
                });
                viewer.schedule_post_action_refresh();
            }
        }
    } else {
        viewer.hover_coords = None;
    }
}

pub(crate) fn build_target_options(snap: &AppSnapshot) -> Vec<(Option<UiTarget>, String)> {
    let mut out = Vec::with_capacity(1 + snap.connected_peers.len());
    for peer in snap.connected_peers.iter().filter(|p| p.connected) {
        let id = peer.device.id.as_str().to_owned();
        out.push((Some(UiTarget::Peer(id.clone())), format!("{id}（已连接）")));
    }
    let local = snap.local_id().to_owned();
    out.push((Some(UiTarget::Local), format!("{local}（本机调试）")));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_viewer_keeps_controls_in_reach() {
        #[derive(Default)]
        struct ViewerTest(RemoteViewerState);
        impl cpui::App for ViewerTest {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                render_viewer_window(ui, &AppSnapshot::default(), &mut self.0, &mut Vec::new());
            }
        }
        let mut app = ViewerTest::default();
        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let mut surface = cpui::Offscreen::new(640., 420., 1.).unwrap();
        for _ in 0..3 {
            ctx.frame(&mut surface, &mut app);
        }
        let nodes = ctx.accessibility().nodes;
        for label in ["预览本机画面", "刷新画面", "收回焦点", "全屏"] {
            let rect = nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("missing {label}"));
            assert!(
                rect.x0 >= 0. && rect.x1 <= 640. && rect.y0 >= 0. && rect.y1 <= 420.,
                "{label} at {rect:?}"
            );
        }
    }

    #[test]
    fn viewer_stays_empty_without_peers_and_discards_stale_responses() {
        let snap = AppSnapshot::default();
        let mut viewer = RemoteViewerState::default();
        viewer.sync_target_from_snapshot(&snap);
        assert!(viewer.target.is_none());
        assert!(viewer.request_capture(None).is_none());

        // Switching target clears prior state and ignores stale responses from old target/request
        viewer.select_target(UiTarget::Peer("win".to_owned()));
        let cmd = viewer.request_capture(None).expect("capture for win");
        let UiCommand::CaptureScreen {
            request_id: old_req_id,
            ..
        } = cmd
        else {
            panic!("expected CaptureScreen");
        };

        // Even a peer literally named "local" stays explicitly typed as UiTarget::Peer("local").
        viewer.select_target(UiTarget::Peer("local".to_owned()));
        assert!(!viewer.in_flight);
        assert_eq!(viewer.target, Some(UiTarget::Peer("local".to_owned())));
        viewer.on_capture_error(
            Some(&UiTarget::Peer("win".to_owned())),
            old_req_id,
            "stale error".to_owned(),
        );
        assert!(viewer.last_error.is_none());

        // Stale frame for old target is ignored
        viewer.on_frame(ScreenshotFrame {
            request_id: old_req_id,
            target: UiTarget::Peer("win".to_owned()),
            width: 1,
            height: 1,
            logical_width: 1,
            logical_height: 1,
            png_bytes: Vec::new(),
        });
        assert!(viewer.last_frame.is_none());
        assert!(viewer.last_error.is_none());
    }

    #[test]
    fn viewer_compact_error_with_stale_frame_stays_in_bounds() {
        #[derive(Default)]
        struct ViewerTest(RemoteViewerState);
        impl cpui::App for ViewerTest {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                render_viewer_window(ui, &AppSnapshot::default(), &mut self.0, &mut Vec::new());
            }
        }

        let mut app = ViewerTest::default();
        app.0.select_target(UiTarget::Local);
        let bitmap = Bitmap::from_rgba(160, 100, vec![0x66; 160 * 100 * 4]).unwrap();
        app.0.last_frame = Some(DecodedRemoteFrame {
            target: UiTarget::Local,
            bitmap,
            width: 160,
            height: 100,
            logical_width: 160,
            logical_height: 100,
            bytes_len: 1024,
            received_at: Instant::now(),
        });
        app.0.last_error = Some("刷新失败：连接已超时，请重试".to_owned());

        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let mut surface = cpui::Offscreen::new(640., 420., 1.).unwrap();
        for _ in 0..3 {
            ctx.frame(&mut surface, &mut app);
        }
        let nodes = ctx.accessibility().nodes;
        for label in [
            "刷新失败：连接已超时，请重试",
            "刷新画面",
            "发送文本",
            "收回焦点",
        ] {
            let rect = nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("missing {label} at 640x420 with stale frame + error"));
            assert!(
                rect.x0 >= -0.5 && rect.x1 <= 640.5 && rect.y0 >= -0.5 && rect.y1 <= 420.5,
                "{label} overflowed 640x420 bounds: {rect:?}"
            );
        }
    }
}
