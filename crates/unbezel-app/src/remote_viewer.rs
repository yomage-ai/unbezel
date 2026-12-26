//! Dedicated independent Remote Screen Viewer window (Option 2 architecture).
//!
//! Decouples live remote screen viewing & interactive control from the main CPUI control center:
//! - Runs in its own top-level desktop window (`REMOTE_VIEWER_WINDOW`) so it can be resized,
//!   moved to another display, pinned always-on-top, or toggled fullscreen independently.
//! - Supports 0-RTT encrypted USP (`unbezel-stream`) live streaming delivering decoded BGRA8 frames
//!   directly into `cpui::Bitmap::from_rgba` (zero PNG roundtrip, zero base64, zero `WebView`),
//!   alongside live telemetry (`FPS · 码率 · RTT`) and adaptive mode switching.
//! - Preserves legacy manual/polling PNG `CaptureScreen` fallback seamlessly.

use std::time::{Duration, Instant};

use cpui::{Bitmap, Color, CursorIcon, IconName, Options, Sizing, Style, Theme, Ui, Window};
use unbezel_runtime::{StreamTelemetrySnapshot, UspStreamMode};

use crate::backend::{ScreenshotFrame, UiCommand, UiTarget, UspUiFrame};
use crate::state::{AppSnapshot, format_bitrate_kbps, format_bytes, format_rtt_us};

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

/// Lifecycle state of an active USP live stream inside the viewer window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum UspStreamStatus {
    #[default]
    Idle,
    Starting,
    Streaming,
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

/// Converts tightly packed BGRA8 screen pixels into opaque RGBA8 for `cpui::Bitmap::from_rgba`
/// with zero PNG roundtrip.
pub(crate) fn bgra_to_rgba_opaque(bgra: &[u8]) -> Vec<u8> {
    let mut rgba = vec![0u8; bgra.len()];
    let (src_chunks, _) = bgra.as_chunks::<4>();
    let (dst_chunks, _) = rgba.as_chunks_mut::<4>();
    for (src, dst) in src_chunks.iter().zip(dst_chunks.iter_mut()) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = 0xFF;
    }
    rgba
}

/// Formats the compact USP live telemetry pill (`FPS · 码率 · RTT`).
pub(crate) fn format_usp_telemetry_badge(tel: &StreamTelemetrySnapshot) -> String {
    format!(
        "{:.0} fps · {} · {}",
        tel.fps.max(0.0),
        format_bitrate_kbps(tel.bitrate_kbps),
        format_rtt_us(tel.rtt_us)
    )
}

/// State for the dedicated Remote Screen Viewer window.
#[derive(Debug)]
pub(crate) struct RemoteViewerState {
    pub(crate) target: Option<UiTarget>,
    pub(crate) click_mode: ClickMode,
    pub(crate) refresh_rate: LiveRefreshRate,
    pub(crate) stream_mode: UspStreamMode,
    pub(crate) stream_status: UspStreamStatus,
    pub(crate) next_stream_request_id: u64,
    pub(crate) active_stream_request_id: u64,
    pub(crate) active_stream_session_id: Option<u64>,
    pub(crate) stream_telemetry: Option<StreamTelemetrySnapshot>,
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
            stream_mode: UspStreamMode::HybridAdaptive,
            stream_status: UspStreamStatus::Idle,
            next_stream_request_id: 1,
            active_stream_request_id: 0,
            active_stream_session_id: None,
            stream_telemetry: None,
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
    pub(crate) fn is_usp_active(&self) -> bool {
        self.stream_status != UspStreamStatus::Idle
    }

    pub(crate) fn clear_frame_state(&mut self) {
        self.in_flight = false;
        self.active_request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.last_frame = None;
        self.last_error = None;
        self.hover_coords = None;
        self.measured_fps = 0.0;
        self.pending_action_refresh_at = None;
        self.stream_telemetry = None;
    }

    /// Starts a 0-RTT USP live stream to the current target in `self.stream_mode`.
    pub(crate) fn start_stream(&mut self) -> Option<UiCommand> {
        let target = self.target.clone()?;
        let req_id = self.next_stream_request_id;
        self.next_stream_request_id = self.next_stream_request_id.saturating_add(1);
        self.active_stream_request_id = req_id;
        self.refresh_rate = LiveRefreshRate::Manual;
        self.pending_action_refresh_at = None;
        self.in_flight = false;
        self.last_error = None;
        self.stream_status = UspStreamStatus::Starting;
        self.active_stream_session_id = None;
        self.stream_telemetry = None;
        Some(UiCommand::StartUspStream {
            request_id: req_id,
            target,
            mode: self.stream_mode,
        })
    }

    /// Stops any active or starting USP live stream and returns the backend command if needed.
    pub(crate) fn stop_stream(&mut self) -> Option<UiCommand> {
        let was_active =
            self.stream_status != UspStreamStatus::Idle || self.active_stream_session_id.is_some();
        let sid = self.active_stream_session_id.take();
        // Advance the active attempt token so in-flight notifications from the stopped attempt
        // can never mutate state or interfere with a subsequent Start attempt.
        self.active_stream_request_id = self.next_stream_request_id;
        self.next_stream_request_id = self.next_stream_request_id.saturating_add(1);
        self.stream_status = UspStreamStatus::Idle;
        self.stream_telemetry = None;
        was_active.then_some(UiCommand::StopUspStream { session_id: sid })
    }

    pub(crate) fn select_target(&mut self, target: UiTarget) -> Option<UiCommand> {
        if self.target.as_ref() != Some(&target) {
            let stop_cmd = self.stop_stream();
            self.target = Some(target);
            self.type_input.clear();
            self.clear_frame_state();
            return stop_cmd;
        }
        None
    }

    pub(crate) fn sync_target_from_snapshot(&mut self, snap: &AppSnapshot) -> Option<UiCommand> {
        let valid = match &self.target {
            Some(UiTarget::Local) => true,
            Some(UiTarget::Peer(id)) => snap
                .connected_peers
                .iter()
                .any(|p| p.connected && p.device.id.as_str() == id),
            None => false,
        };
        if !valid && self.target.take().is_some() {
            let stop_cmd = self.stop_stream();
            self.clear_frame_state();
            self.type_input.clear();
            self.refresh_rate = LiveRefreshRate::Manual;
            return stop_cmd;
        }
        None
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

    pub(crate) fn matches_active_usp_frame(&self, frame: &UspUiFrame) -> bool {
        self.target.as_ref() == Some(&frame.target)
            && self.stream_status != UspStreamStatus::Idle
            && frame.request_id == self.active_stream_request_id
            && self
                .active_stream_session_id
                .is_none_or(|sid| sid == frame.session_id)
    }

    pub(crate) fn on_usp_started(
        &mut self,
        request_id: u64,
        session_id: u64,
        target: &UiTarget,
        mode: UspStreamMode,
    ) {
        if self.target.as_ref() != Some(target)
            || request_id != self.active_stream_request_id
            || self.stream_status == UspStreamStatus::Idle
        {
            return;
        }
        self.active_stream_session_id = Some(session_id);
        self.stream_mode = mode;
        self.stream_status = UspStreamStatus::Streaming;
        self.last_error = None;
    }

    pub(crate) fn on_usp_frame(&mut self, frame: UspUiFrame) {
        if !self.matches_active_usp_frame(&frame) {
            return;
        }
        let expected_len = (frame.width as usize)
            .saturating_mul(frame.height as usize)
            .saturating_mul(4);
        if frame.width == 0 || frame.height == 0 || frame.bgra.len() != expected_len {
            return;
        }
        let rgba = bgra_to_rgba_opaque(&frame.bgra);
        let Some(bitmap) = Bitmap::from_rgba(frame.width, frame.height, rgba) else {
            self.last_error = Some("构建 USP 实时画面位图失败".to_owned());
            return;
        };
        let now = Instant::now();
        self.active_stream_session_id = Some(frame.session_id);
        self.stream_status = UspStreamStatus::Streaming;
        self.in_flight = false;
        self.last_error = None;
        self.measured_fps = frame.telemetry.fps;
        self.stream_telemetry = Some(frame.telemetry);
        self.last_frame = Some(DecodedRemoteFrame {
            target: frame.target,
            bitmap,
            width: frame.width,
            height: frame.height,
            logical_width: frame.logical_width.max(1),
            logical_height: frame.logical_height.max(1),
            bytes_len: frame.bgra.len(),
            received_at: now,
        });
    }

    pub(crate) fn on_usp_telemetry(
        &mut self,
        request_id: u64,
        target: &UiTarget,
        telemetry: StreamTelemetrySnapshot,
    ) {
        if self.target.as_ref() != Some(target)
            || request_id != self.active_stream_request_id
            || self.stream_status == UspStreamStatus::Idle
            || self
                .active_stream_session_id
                .is_some_and(|sid| sid != telemetry.session_id)
        {
            return;
        }
        self.measured_fps = telemetry.fps;
        self.stream_telemetry = Some(telemetry);
    }

    pub(crate) fn on_usp_stopped(
        &mut self,
        request_id: u64,
        session_id: Option<u64>,
        target: &UiTarget,
        reason: Option<String>,
        is_error: bool,
    ) {
        if self.target.as_ref() != Some(target) {
            return;
        }
        if request_id > 0 && request_id != self.active_stream_request_id {
            return;
        }
        if let (Some(active), Some(stopped)) = (self.active_stream_session_id, session_id)
            && active != stopped
        {
            return;
        }
        self.stream_status = UspStreamStatus::Idle;
        self.active_stream_session_id = None;
        self.stream_telemetry = None;
        if is_error && let Some(err) = reason {
            self.last_error = Some(err);
        }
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
        if self.is_usp_active() {
            return;
        }
        if self.auto_refresh_after_action && self.refresh_rate == LiveRefreshRate::Manual {
            self.pending_action_refresh_at = Some(Instant::now() + Duration::from_millis(260));
        }
    }

    pub(crate) fn poll_scheduled_capture(&mut self, ui: &mut Ui<'_>) -> Option<UiCommand> {
        if self.is_usp_active() {
            return None;
        }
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
    if let Some(cmd) = viewer.sync_target_from_snapshot(snap) {
        commands.push(cmd);
    }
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
    let (win_w, win_h) = ui.window_size();
    let compact = win_w < 820.0;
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
    let stream_mode_options = [
        (UspStreamMode::HybridAdaptive, "混合自适应"),
        (UspStreamMode::UltraLowLatencyVideo, "极速视频"),
        (UspStreamMode::SharpDesktop, "锐利办公"),
    ];

    ui.column()
        .w_fill()
        .h_fill()
        .bg(Color::hex(0x131722))
        .children(|ui| {
            // Light capsule header (two clean compact rows so 640x420 never overflows)
            ui.column()
                .w_fill()
                .px(if compact { 12 } else { 14 })
                .py(if compact { 6 } else { 8 })
                .gap(6)
                .bg(theme.surface)
                .children(|ui| {
                    ui.with_theme(pill_theme, |ui| {
                        // Row 1: Target, click mode, legacy PNG refresh controls, pin & fullscreen
                        ui.row()
                            .w_fill()
                            .gap(if compact { 6 } else { 8 })
                            .items_center()
                            .children(|ui| {
                                if !compact {
                                    ui.text("目标").text_sm().muted();
                                }
                                let prev_target = viewer.target.clone();
                                if ui
                                    .select(&mut viewer.target, &targets)
                                    .small()
                                    .w(if compact { 148 } else { 184 })
                                    .changed()
                                    && viewer.target != prev_target
                                {
                                    if let Some(stop_cmd) = viewer.stop_stream() {
                                        commands.push(stop_cmd);
                                    }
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
                                    .w(if compact { 96 } else { 114 })
                                    .changed()
                                    && viewer.refresh_rate != LiveRefreshRate::Manual
                                {
                                    if let Some(stop_cmd) = viewer.stop_stream() {
                                        commands.push(stop_cmd);
                                    }
                                    if let Some(cmd) = viewer.request_capture(None) {
                                        commands.push(cmd);
                                    }
                                }

                                if ui
                                    .button(if viewer.in_flight {
                                        "获取中…"
                                    } else {
                                        "刷新画面"
                                    })
                                    .outline()
                                    .small()
                                    .disabled(viewer.in_flight || viewer.target.is_none())
                                    .clicked()
                                    && let Some(cmd) = viewer.request_capture(None)
                                {
                                    commands.push(cmd);
                                }

                                ui.spacer();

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

                        // Row 2: USP live stream toggle, mode selector, live telemetry badge & meta
                        ui.row()
                            .w_fill()
                            .gap(if compact { 6 } else { 8 })
                            .items_center()
                            .children(|ui| {
                                if viewer.is_usp_active() {
                                    if ui.button("停止串流").danger().small().clicked()
                                        && let Some(cmd) = viewer.stop_stream()
                                    {
                                        commands.push(cmd);
                                    }
                                } else if ui
                                    .button("开启极速串流")
                                    .primary()
                                    .small()
                                    .disabled(viewer.target.is_none())
                                    .clicked()
                                    && let Some(cmd) = viewer.start_stream()
                                {
                                    commands.push(cmd);
                                }

                                if ui
                                    .select(&mut viewer.stream_mode, &stream_mode_options)
                                    .small()
                                    .w(if compact { 104 } else { 116 })
                                    .changed()
                                    && viewer.is_usp_active()
                                    && let Some(cmd) = viewer.start_stream()
                                {
                                    commands.push(cmd);
                                }

                                match viewer.stream_status {
                                    UspStreamStatus::Starting => {
                                        ui.badge("连接串流中…").primary();
                                    }
                                    UspStreamStatus::Streaming => {
                                        if let Some(ref tel) = viewer.stream_telemetry {
                                            ui.badge(format_usp_telemetry_badge(tel)).success();
                                            if win_w >= 880.0
                                                && (tel.loss_pct >= 0.1 || tel.fec_recovered > 0)
                                            {
                                                ui.text(format!(
                                                    "丢包 {:.1}% · FEC {}",
                                                    tel.loss_pct, tel.fec_recovered
                                                ))
                                                .text_sm()
                                                .mono()
                                                .muted()
                                                .truncate();
                                            }
                                        } else {
                                            ui.badge("极速串流中").success();
                                        }
                                    }
                                    UspStreamStatus::Idle => {
                                        if win_w >= 760.0 {
                                            ui.text("USP 0-RTT 加密低延迟串流")
                                                .text_sm()
                                                .muted()
                                                .truncate();
                                        }
                                    }
                                }

                                ui.spacer();

                                if win_w >= 960.0
                                    && let Some((hx, hy)) = viewer.hover_coords
                                {
                                    ui.badge(format!("({hx:.0}, {hy:.0})")).primary();
                                }

                                if win_w >= 780.0
                                    && let Some(ref frame) = viewer.last_frame
                                {
                                    let meta = if viewer.is_usp_active() {
                                        format!("{}×{}", frame.width, frame.height)
                                    } else if viewer.measured_fps >= 0.8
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
                            });
                    });
                });

            ui.separator();

            // Interactive dark neutral showcase viewport so light remote displays stand out sharply
            let err_h = if viewer.last_error.is_some() {
                44.0
            } else {
                0.0
            };
            let header_and_footer_h = if compact { 154.0 } else { 164.0 };
            let viewport_w = (win_w - 28.0).max(240.0);
            let viewport_h = (win_h - header_and_footer_h - err_h).max(110.0);

            ui.container(
                Style::column()
                    .w_fill()
                    .h(Sizing::FILL)
                    .p(if compact { 10 } else { 14 })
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
                .px(if compact { 12 } else { 14 })
                .py(if compact { 8 } else { 10 })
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
        .p(24)
        .gap(10)
        .rounded(16)
        .bg(Color::hex(0x1C2232))
        .border(1, Color::hex(0x2D364D))
        .items_center()
        .children(|ui| {
            ui.icon(IconName::Monitor)
                .size(32)
                .text_color(Color::hex(0x6C8CFF));
            if viewer.target.is_none() {
                ui.text("选择要查看的设备")
                    .font_semibold()
                    .text_color(stage_fg);
                ui.text("在上方选择设备。尚未连接时，请先到「设备」添加电脑或手机。")
                    .text_sm()
                    .text_color(stage_muted);
                if ui.button("预览本机画面").primary().small().clicked() {
                    if let Some(stop_cmd) = viewer.select_target(UiTarget::Local) {
                        commands.push(stop_cmd);
                    }
                    if let Some(cmd) = viewer.request_capture(None) {
                        commands.push(cmd);
                    }
                }
            } else if viewer.stream_status == UspStreamStatus::Starting {
                ui.text("正在建立极速串流")
                    .font_semibold()
                    .text_color(stage_fg);
                ui.text("正在通过加密控制通道协商 USP 媒体端口与密钥…")
                    .text_sm()
                    .text_color(stage_muted);
            } else {
                ui.text("查看实时画面").font_semibold().text_color(stage_fg);
                ui.text("点击「开启极速串流」体验低延迟加密画面，或点「刷新画面」获取单帧。")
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
    if draw_h > max_h.max(80.0) {
        draw_h = max_h.max(80.0);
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
    use std::sync::Arc;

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
        for label in [
            "预览本机画面",
            "刷新画面",
            "开启极速串流",
            "收回焦点",
            "全屏",
        ] {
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
            "开启极速串流",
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

    #[test]
    fn usp_streaming_toolbar_telemetry_and_bgra_frame_stay_in_bounds_at_640x420() {
        #[derive(Default)]
        struct ViewerTest(RemoteViewerState);
        impl cpui::App for ViewerTest {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                render_viewer_window(ui, &AppSnapshot::default(), &mut self.0, &mut Vec::new());
            }
        }

        // Verify exact BGRA -> opaque RGBA pixel conversion (zero PNG roundtrip).
        let rgba = bgra_to_rgba_opaque(&[0x11, 0x22, 0x33, 0x00, 0xAA, 0xBB, 0xCC, 0x44]);
        assert_eq!(rgba, vec![0x33, 0x22, 0x11, 0xFF, 0xCC, 0xBB, 0xAA, 0xFF]);

        let mut app = ViewerTest::default();
        app.0.select_target(UiTarget::Local);
        let start_cmd = app.0.start_stream().expect("start stream cmd");
        let UiCommand::StartUspStream {
            request_id: req_id,
            target: UiTarget::Local,
            mode: UspStreamMode::HybridAdaptive,
        } = start_cmd
        else {
            panic!("expected StartUspStream(Local, HybridAdaptive)");
        };
        app.0
            .on_usp_started(req_id, 42, &UiTarget::Local, UspStreamMode::HybridAdaptive);

        // Deliver a live BGRA8 USP frame directly (zero PNG encoding).
        let telemetry = StreamTelemetrySnapshot {
            session_id: 42,
            fps: 60.0,
            bitrate_kbps: 4_200,
            rtt_us: 1_200,
            loss_pct: 0.0,
            fec_recovered: 0,
            idle_ratio: 0.0,
            mode_label: "混合自适应".to_owned(),
        };
        let mut bgra = vec![0u8; 160 * 90 * 4];
        for px in bgra.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[0xF5, 0x4E, 0x28, 0xFF]);
        }
        app.0.on_usp_frame(UspUiFrame {
            request_id: req_id,
            session_id: 42,
            target: UiTarget::Local,
            width: 160,
            height: 90,
            logical_width: 1600,
            logical_height: 900,
            bgra: Arc::new(bgra),
            telemetry: telemetry.clone(),
        });
        assert_eq!(app.0.stream_status, UspStreamStatus::Streaming);
        assert!(app.0.last_frame.is_some());

        let expected_badge = format_usp_telemetry_badge(&telemetry);
        assert_eq!(expected_badge, "60 fps · 4.2 Mbps · 1.2 ms");

        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let mut surface = cpui::Offscreen::new(640., 420., 1.).unwrap();
        for _ in 0..3 {
            ctx.frame(&mut surface, &mut app);
        }
        let nodes = ctx.accessibility().nodes;
        for label in [
            "停止串流",
            "混合自适应",
            expected_badge.as_str(),
            "刷新画面",
            "发送文本",
            "收回焦点",
            "全屏",
        ] {
            let rect = nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label) || n.value() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| {
                    panic!("missing streaming control/telemetry {label:?} at 640x420")
                });
            assert!(
                rect.x0 >= -0.5 && rect.x1 <= 640.5 && rect.y0 >= -0.5 && rect.y1 <= 420.5,
                "streaming control {label:?} overflowed 640x420 bounds: {rect:?}"
            );
        }
    }

    #[test]
    fn usp_stream_discards_stale_sessions_and_auto_stops_on_switch_or_disconnect() {
        let mut viewer = RemoteViewerState::default();
        viewer.select_target(UiTarget::Peer("win-a".to_owned()));
        let UiCommand::StartUspStream {
            request_id: req1, ..
        } = viewer.start_stream().expect("start win-a")
        else {
            panic!("expected StartUspStream");
        };
        viewer.on_usp_started(
            req1,
            7,
            &UiTarget::Peer("win-a".to_owned()),
            UspStreamMode::SharpDesktop,
        );

        // Stale frame from another session ID or another target must be ignored.
        viewer.on_usp_frame(UspUiFrame {
            request_id: req1,
            session_id: 999,
            target: UiTarget::Peer("win-a".to_owned()),
            width: 4,
            height: 4,
            logical_width: 4,
            logical_height: 4,
            bgra: Arc::new(vec![0xFF; 4 * 4 * 4]),
            telemetry: StreamTelemetrySnapshot {
                session_id: 999,
                fps: 30.0,
                bitrate_kbps: 500,
                rtt_us: 800,
                loss_pct: 0.0,
                fec_recovered: 0,
                idle_ratio: 0.0,
                mode_label: "锐利办公".to_owned(),
            },
        });
        assert!(viewer.last_frame.is_none());

        // Switching target automatically emits StopUspStream for session 7.
        let stop_on_switch = viewer.select_target(UiTarget::Peer("win-b".to_owned()));
        assert!(matches!(
            stop_on_switch,
            Some(UiCommand::StopUspStream {
                session_id: Some(7)
            })
        ));
        assert_eq!(viewer.stream_status, UspStreamStatus::Idle);

        // Starting stream on win-b and then disconnecting (empty snapshot) auto-stops session 8.
        let UiCommand::StartUspStream {
            request_id: req2, ..
        } = viewer.start_stream().expect("start win-b")
        else {
            panic!("expected StartUspStream");
        };
        viewer.on_usp_started(
            req2,
            8,
            &UiTarget::Peer("win-b".to_owned()),
            UspStreamMode::UltraLowLatencyVideo,
        );
        let stop_on_disconnect = viewer.sync_target_from_snapshot(&AppSnapshot::default());
        assert!(matches!(
            stop_on_disconnect,
            Some(UiCommand::StopUspStream {
                session_id: Some(8)
            })
        ));
        assert_eq!(viewer.stream_status, UspStreamStatus::Idle);
        assert!(viewer.target.is_none());
    }

    #[test]
    fn usp_stream_rapid_stop_start_and_mode_switch_ignore_stale_events() {
        let mut viewer = RemoteViewerState::default();
        let peer = UiTarget::Peer("mac-remote".to_owned());
        viewer.select_target(peer.clone());

        // 1. Start attempt 1 (session 10).
        let UiCommand::StartUspStream {
            request_id: req1, ..
        } = viewer.start_stream().unwrap()
        else {
            panic!("expected StartUspStream");
        };
        viewer.on_usp_started(req1, 10, &peer, UspStreamMode::HybridAdaptive);
        assert_eq!(viewer.stream_status, UspStreamStatus::Streaming);
        assert_eq!(viewer.active_stream_session_id, Some(10));

        // 2. Rapid Stop -> Start (attempt 2): delayed UspStreamStopped(req1, 10) must NOT kill
        //    the newly Starting attempt 2!
        assert!(matches!(
            viewer.stop_stream(),
            Some(UiCommand::StopUspStream {
                session_id: Some(10)
            })
        ));
        let UiCommand::StartUspStream {
            request_id: req2, ..
        } = viewer.start_stream().unwrap()
        else {
            panic!("expected StartUspStream");
        };
        assert_ne!(req1, req2);
        assert_eq!(viewer.stream_status, UspStreamStatus::Starting);

        viewer.on_usp_stopped(req1, Some(10), &peer, Some("stale stop".to_owned()), true);
        assert_eq!(
            viewer.stream_status,
            UspStreamStatus::Starting,
            "stale Stopped from prior attempt must not drop new Starting attempt to Idle"
        );
        assert!(viewer.last_error.is_none());

        // 3. Mode switch while Starting/Streaming: stale Frame/Telemetry from attempt 1 must NOT
        //    re-bind `active_stream_session_id = Some(10)` while attempt 2 is waiting to start!
        let stale_tel = StreamTelemetrySnapshot {
            session_id: 10,
            fps: 60.0,
            bitrate_kbps: 2_000,
            rtt_us: 900,
            loss_pct: 0.0,
            fec_recovered: 0,
            idle_ratio: 0.0,
            mode_label: "混合自适应".to_owned(),
        };
        viewer.on_usp_frame(UspUiFrame {
            request_id: req1,
            session_id: 10,
            target: peer.clone(),
            width: 4,
            height: 4,
            logical_width: 4,
            logical_height: 4,
            bgra: Arc::new(vec![0xAA; 4 * 4 * 4]),
            telemetry: stale_tel.clone(),
        });
        viewer.on_usp_telemetry(req1, &peer, stale_tel);
        assert_eq!(viewer.active_stream_session_id, None);
        assert!(viewer.last_frame.is_none());
        assert!(viewer.stream_telemetry.is_none());

        // 4. Now attempt 2 starts (session 11) and delivers its frame cleanly!
        viewer.on_usp_started(req2, 11, &peer, UspStreamMode::SharpDesktop);
        assert_eq!(viewer.stream_status, UspStreamStatus::Streaming);
        assert_eq!(viewer.active_stream_session_id, Some(11));

        let fresh_tel = StreamTelemetrySnapshot {
            session_id: 11,
            fps: 58.0,
            bitrate_kbps: 800,
            rtt_us: 600,
            loss_pct: 0.0,
            fec_recovered: 0,
            idle_ratio: 0.0,
            mode_label: "锐利办公".to_owned(),
        };
        viewer.on_usp_frame(UspUiFrame {
            request_id: req2,
            session_id: 11,
            target: peer,
            width: 4,
            height: 4,
            logical_width: 4,
            logical_height: 4,
            bgra: Arc::new(vec![0xBB; 4 * 4 * 4]),
            telemetry: fresh_tel,
        });
        assert!(viewer.last_frame.is_some());
        assert_eq!(viewer.stream_telemetry.as_ref().unwrap().session_id, 11);
    }
}
