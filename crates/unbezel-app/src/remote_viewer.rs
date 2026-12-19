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

use cpui::{Bitmap, Color, CursorIcon, Options, Sizing, Style, Ui, Window};

use crate::backend::{ScreenshotFrame, UiCommand};
use crate::state::{AppSnapshot, format_bytes};

pub(crate) fn viewer_window() -> Window {
    Window::named("unbezel_remote_screen")
}

pub(crate) fn viewer_window_options(target: &str) -> Options {
    let title = if target.is_empty() {
        "Unbezel — 独立实时画面".to_owned()
    } else {
        format!("Unbezel 实时画面 — {target}")
    };
    Options::new(title)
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
    pub(crate) target: String,
    pub(crate) bitmap: Bitmap,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) logical_width: u32,
    pub(crate) logical_height: u32,
    pub(crate) bytes_len: usize,
    pub(crate) received_at: Instant,
}

/// State for the dedicated Remote Screen Viewer window and inline preview thumbnail.
#[derive(Debug)]
pub(crate) struct RemoteViewerState {
    pub(crate) target: String,
    pub(crate) click_mode: ClickMode,
    pub(crate) refresh_rate: LiveRefreshRate,
    pub(crate) auto_refresh_after_action: bool,
    pub(crate) always_on_top: bool,
    pub(crate) fullscreen: bool,
    pub(crate) type_input: String,
    pub(crate) in_flight: bool,
    pub(crate) next_request_id: u64,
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
            target: String::new(),
            click_mode: ClickMode::Left,
            refresh_rate: LiveRefreshRate::Manual,
            auto_refresh_after_action: true,
            always_on_top: false,
            fullscreen: false,
            type_input: String::new(),
            in_flight: false,
            next_request_id: 1,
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
    pub(crate) fn sync_target_from_snapshot(&mut self, snap: &AppSnapshot) {
        let still_valid = !self.target.is_empty()
            && (self.target == snap.local_id()
                || snap
                    .connected_peers
                    .iter()
                    .any(|p| p.device.id.as_str() == self.target));
        if !still_valid {
            if let Some(first) = snap.connected_peers.first() {
                first.device.id.as_str().clone_into(&mut self.target);
            } else {
                snap.local_id().clone_into(&mut self.target);
            }
        }
    }

    pub(crate) fn request_capture(&mut self, max_width: Option<u32>) -> Option<UiCommand> {
        if self.target.is_empty() || self.in_flight {
            return None;
        }
        let req_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.in_flight = true;
        self.last_request_at = Some(Instant::now());
        self.last_error = None;
        Some(UiCommand::CaptureScreen {
            target: self.target.clone(),
            max_width: max_width.or_else(|| Some(self.refresh_rate.max_width())),
            request_id: req_id,
        })
    }

    pub(crate) fn on_frame(&mut self, frame: ScreenshotFrame) {
        self.in_flight = false;
        self.last_error = None;
        let now = Instant::now();
        if let Some(ref prev) = self.last_frame {
            let dt = now.saturating_duration_since(prev.received_at).as_secs_f32();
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

    pub(crate) fn on_capture_error(&mut self, err: String) {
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

    let title = format!("Unbezel 实时画面 — {}", viewer.target);
    ui.set_title(&title);

    let theme = ui.theme();
    let targets = build_target_options(snap);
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
        .bg(Color::hex(0x0D111A))
        .children(|ui| {
            // Top control toolbar
            ui.row()
                .w_fill()
                .px(14)
                .py(10)
                .gap(10)
                .bg(theme.surface)
                .items_center()
                .children(|ui| {
                    ui.text("目标").text_sm().muted();
                    if ui.select(&mut viewer.target, &targets).small().w(140).changed() {
                        viewer.last_frame = None;
                        if let Some(cmd) = viewer.request_capture(None) {
                            commands.push(cmd);
                        }
                    }

                    ui.segmented(&mut viewer.click_mode)
                        .small()
                        .children(|s| {
                            s.item(ClickMode::Left, "左键");
                            s.item(ClickMode::Double, "双击");
                            s.item(ClickMode::Right, "右键");
                        });

                    if ui
                        .select(&mut viewer.refresh_rate, &rate_options)
                        .small()
                        .w(118)
                        .changed()
                        && viewer.refresh_rate != LiveRefreshRate::Manual
                        && let Some(cmd) = viewer.request_capture(None)
                    {
                        commands.push(cmd);
                    }

                    if ui
                        .button(if viewer.in_flight { "获取中…" } else { "刷新画面" })
                        .primary()
                        .small()
                        .disabled(viewer.in_flight)
                        .clicked()
                        && let Some(cmd) = viewer.request_capture(None)
                    {
                        commands.push(cmd);
                    }

                    ui.spacer();

                    if let Some((hx, hy)) = viewer.hover_coords {
                        ui.badge(format!("({hx:.0}, {hy:.0})")).primary();
                    }

                    if let Some(ref frame) = viewer.last_frame {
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
                        ui.text(meta).text_sm().mono().muted();
                    }

                    if ui
                        .button(if viewer.always_on_top { "取消置顶" } else { "置顶" })
                        .outline()
                        .small()
                        .clicked()
                    {
                        viewer.always_on_top = !viewer.always_on_top;
                        ui.set_always_on_top(viewer.always_on_top);
                    }

                    if ui
                        .button(if viewer.fullscreen { "退出全屏" } else { "全屏" })
                        .outline()
                        .small()
                        .clicked()
                    {
                        viewer.fullscreen = !viewer.fullscreen;
                        ui.set_fullscreen(viewer.fullscreen);
                    }
                });

            ui.separator();

            // Main dark interactive screen viewport
            let (win_w, win_h) = ui.window_size();
            let viewport_w = (win_w - 24.0).max(240.0);
            let viewport_h = (win_h - 118.0).max(180.0);

            ui.container(
                Style::column()
                    .w_fill()
                    .h(Sizing::FILL)
                    .p(12)
                    .items_center()
                    .justify_center(),
            )
            .children(|ui| {
                render_interactive_frame_surface(
                    ui,
                    viewer,
                    viewport_w,
                    viewport_h,
                    commands,
                );
            });

            ui.separator();

            // Bottom quick text input & focus control bar
            ui.row()
                .w_fill()
                .px(14)
                .py(10)
                .gap(8)
                .bg(theme.surface)
                .items_center()
                .children(|ui| {
                    let input_resp = ui
                        .text_input(&mut viewer.type_input)
                        .placeholder("输入文本发送到远端设备（支持中文 IME，按 Enter 立即发送）")
                        .w(Sizing::FILL)
                        .small()
                        .response();
                    let send_clicked = ui.button("发送文本").primary().small().clicked();
                    if (input_resp.submitted() || send_clicked)
                        && !viewer.type_input.is_empty()
                    {
                        let text = std::mem::take(&mut viewer.type_input);
                        commands.push(UiCommand::RemoteType {
                            target: viewer.target.clone(),
                            text,
                        });
                        viewer.schedule_post_action_refresh();
                    }
                    ui.checkbox(&mut viewer.auto_refresh_after_action, "操作后刷新");
                    if ui.button("收回焦点").outline().small().clicked() {
                        commands.push(UiCommand::EmergencyEscape);
                    }
                });
        });
}

/// Renders the interactive bitmap frame (shared by both the dedicated viewer window and inline preview).
pub(crate) fn render_interactive_frame_surface(
    ui: &mut Ui<'_>,
    viewer: &mut RemoteViewerState,
    max_w: f32,
    max_h: f32,
    commands: &mut Vec<UiCommand>,
) {
    if let Some(ref err) = viewer.last_error {
        ui.alert(err).danger();
    }

    let Some(frame) = viewer.last_frame.clone() else {
        ui.column()
            .p(28)
            .gap(10)
            .items_center()
            .children(|ui| {
                ui.text("独立实时画面窗口已就绪")
                    .font_semibold()
                    .text_color(Color::hex(0xE2E8F0));
                ui.text("点击上方「刷新画面」或选择实时帧率，加载后点击画面任意位置即可发送精确坐标点击。")
                    .text_sm()
                    .text_color(Color::hex(0x94A3B8));
                if ui
                    .button("立即获取远端画面")
                    .primary()
                    .disabled(viewer.in_flight)
                    .clicked()
                    && let Some(cmd) = viewer.request_capture(None)
                {
                    commands.push(cmd);
                }
            });
        viewer.hover_coords = None;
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
        .alt(format!("{} 远端实时画面", frame.target))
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

pub(crate) fn build_target_options(snap: &AppSnapshot) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(1 + snap.connected_peers.len());
    for peer in &snap.connected_peers {
        let id = peer.device.id.as_str().to_owned();
        out.push((id.clone(), format!("{id}（已连接）")));
    }
    let local = snap.local_id().to_owned();
    out.push((local.clone(), format!("{local}（本机）")));
    out
}
