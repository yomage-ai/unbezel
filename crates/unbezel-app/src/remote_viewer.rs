//! Dedicated independent Remote Screen Viewer window (Option 2 architecture).
//!
//! Decouples live remote screen viewing & interactive control from the main CPUI control center:
//! - Runs in its own top-level desktop window (`REMOTE_VIEWER_WINDOW`) so it can be resized,
//!   moved to another display, pinned always-on-top, or toggled fullscreen independently.
//! - Supports 0-RTT encrypted USP (`unbezel-stream`) live streaming delivering pre-converted
//!   opaque RGBA8 `Arc<[u8]>` frames zero-copy straight into `cpui::Bitmap::from_rgba` (zero PNG
//!   roundtrip, zero UI-thread pixel copy, zero `WebView`), alongside native high-res / `HiDPI`
//!   presets (`1600`, `2560`, `3840`/原生), live telemetry (`模式 · FPS · 码率 · RTT · FEC · 静默`),
//!   and pixel-accurate cursor coordinate overlay.
//! - Preserves legacy manual/polling PNG `CaptureScreen` fallback seamlessly.

use std::time::{Duration, Instant};

use cpui::{Bitmap, Color, CursorIcon, IconName, Options, Rect, Sizing, Style, Theme, Ui, Window};
use unbezel_runtime::{StreamTelemetrySnapshot, UspStreamMode};

use crate::backend::{ScreenshotFrame, UiCommand, UiTarget, UspUiFrame};
use crate::state::{AppSnapshot, format_bitrate_kbps, format_bytes, format_prep_us, format_rtt_us};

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

/// Upper width presets for USP live streaming (`1600`, `2560`, or native up to `3840` / 4K).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum StreamResolutionPreset {
    Standard1600,
    Qhd2560,
    #[default]
    Native4K,
}

impl StreamResolutionPreset {
    pub(crate) const fn max_width(self) -> u32 {
        match self {
            Self::Standard1600 => 1600,
            Self::Qhd2560 => 2560,
            Self::Native4K => 3840,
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

/// Formats the compact USP live telemetry pill (`FPS · 码率 · RTT`).
pub(crate) fn format_usp_telemetry_badge(tel: &StreamTelemetrySnapshot) -> String {
    format!(
        "{:.0} fps · {} · {}",
        tel.fps.max(0.0),
        format_bitrate_kbps(tel.bitrate_kbps),
        format_rtt_us(tel.rtt_us)
    )
}

/// Formats secondary live telemetry shown inline on wider viewer windows (FEC, idle ratio, loss,
/// transport fallback, and receiver frame-prep latency).
pub(crate) fn format_usp_telemetry_secondary(
    tel: &StreamTelemetrySnapshot,
    include_prep: bool,
) -> String {
    let idle_pct = (tel.idle_ratio.clamp(0.0, 1.0) * 100.0).round() as u32;
    let mut parts = Vec::with_capacity(5);
    if tel.quic_fallback {
        parts.push(tel.transport_label().to_owned());
    }
    if tel.loss_pct >= 0.1 {
        parts.push(format!("丢包 {:.1}%", tel.loss_pct));
    }
    parts.push(format!("FEC {}", tel.fec_recovered));
    parts.push(format!("静默 {idle_pct}%"));
    if include_prep && tel.frame_prep_us > 0 {
        parts.push(format!("准备 {}", format_prep_us(tel.frame_prep_us)));
    }
    parts.join(" · ")
}

/// Formats full USP telemetry details for badge hover tooltip so every metric stays inspectable
/// even in compact 640×420 windows.
pub(crate) fn format_usp_telemetry_detail(tel: &StreamTelemetrySnapshot) -> String {
    let idle_pct = (tel.idle_ratio.clamp(0.0, 1.0) * 100.0).round() as u32;
    let transport = tel.transport_label();
    format!(
        "{} ({transport}) · {:.1} fps · {} · RTT {} · 丢包 {:.1}% · FEC 恢复 {} · 静默省流 {idle_pct}% · 帧准备 {}",
        tel.mode_label,
        tel.fps.max(0.0),
        format_bitrate_kbps(tel.bitrate_kbps),
        format_rtt_us(tel.rtt_us),
        tel.loss_pct.max(0.0),
        tel.fec_recovered,
        format_prep_us(tel.frame_prep_us),
    )
}

/// Computes aspect-preserving fitted logical surface size snapped cleanly to the display's `HiDPI`
/// physical pixel grid so 1080p, 2K, 3440×1440, Retina, and 4K frames render sharply within bounds.
pub(crate) fn compute_fitted_surface_size(
    bitmap_w: u32,
    bitmap_h: u32,
    max_w: f32,
    max_h: f32,
    scale_factor: f32,
) -> (f32, f32) {
    let bw = bitmap_w.max(1) as f32;
    let bh = bitmap_h.max(1) as f32;
    let bound_w = max_w.max(120.0);
    let bound_h = max_h.max(80.0);
    let aspect = bw / bh;
    let (mut draw_w, mut draw_h) = (bound_w, bound_w / aspect);
    if draw_h > bound_h {
        draw_h = bound_h;
        draw_w = draw_h * aspect;
    }
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let snap = |v: f32| ((v * scale).floor() / scale).max(1.0);
    (snap(draw_w).min(bound_w), snap(draw_h).min(bound_h))
}

/// Maps a CPUI window-logical pointer position over the interactive remote frame `rect` into
/// remote OS logical pointer coordinates clamped to `0..=logical_width-1 × 0..=logical_height-1`.
pub(crate) fn map_pointer_to_remote_logical(
    pointer: (f32, f32),
    rect: Rect,
    subtree_scale: f32,
    logical_width: u32,
    logical_height: u32,
) -> Option<(f32, f32, f32, f32)> {
    let scale = if subtree_scale.is_finite() && subtree_scale > 0.0 {
        subtree_scale
    } else {
        1.0
    };
    let local_w = rect.w / scale;
    let local_h = rect.h / scale;
    if local_w <= 1.0 || local_h <= 1.0 || logical_width == 0 || logical_height == 0 {
        return None;
    }
    let local_x = ((pointer.0 - rect.x) / scale).clamp(0.0, local_w);
    let local_y = ((pointer.1 - rect.y) / scale).clamp(0.0, local_h);
    let nx = (local_x / local_w).clamp(0.0, 1.0);
    let ny = (local_y / local_h).clamp(0.0, 1.0);
    let max_x = logical_width.saturating_sub(1) as f32;
    let max_y = logical_height.saturating_sub(1) as f32;
    Some((nx * max_x, ny * max_y, local_x, local_y))
}

/// State for the dedicated Remote Screen Viewer window.
#[derive(Debug)]
pub(crate) struct RemoteViewerState {
    pub(crate) target: Option<UiTarget>,
    pub(crate) click_mode: ClickMode,
    pub(crate) refresh_rate: LiveRefreshRate,
    pub(crate) stream_mode: UspStreamMode,
    pub(crate) resolution_preset: StreamResolutionPreset,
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
    pub(crate) hover_local_pos: Option<(f32, f32)>,
    pub(crate) last_click_feedback: Option<(f32, f32, Instant)>,
    pub(crate) measured_fps: f32,
}

impl Default for RemoteViewerState {
    fn default() -> Self {
        Self {
            target: None,
            click_mode: ClickMode::Left,
            refresh_rate: LiveRefreshRate::Manual,
            stream_mode: UspStreamMode::HybridAdaptive,
            resolution_preset: StreamResolutionPreset::Native4K,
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
            hover_local_pos: None,
            last_click_feedback: None,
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
        self.hover_local_pos = None;
        self.last_click_feedback = None;
        self.measured_fps = 0.0;
        self.pending_action_refresh_at = None;
        self.stream_telemetry = None;
    }

    /// Starts a 0-RTT USP live stream to the current target in `self.stream_mode` with
    /// `self.resolution_preset.max_width()`.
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
            max_width: self.resolution_preset.max_width(),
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
        if frame.width == 0 || frame.height == 0 || frame.rgba.len() != expected_len {
            return;
        }
        let bytes_len = frame.rgba.len();
        // Zero-copy handoff: `frame.rgba` is already opaque RGBA8 in `Arc<[u8]>`, accepted
        // directly by `cpui::Bitmap::from_rgba` with zero UI-thread allocation or pixel copy.
        let Some(bitmap) = Bitmap::from_rgba(frame.width, frame.height, frame.rgba) else {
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
            bytes_len,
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
    let resolution_options = [
        (StreamResolutionPreset::Native4K, "原生 4K"),
        (StreamResolutionPreset::Qhd2560, "2K 2560"),
        (StreamResolutionPreset::Standard1600, "轻量 1600"),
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

                        // Row 2: USP live stream toggle, mode & resolution cap selectors, live telemetry & meta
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
                                    .w(if compact { 96 } else { 112 })
                                    .changed()
                                    && viewer.is_usp_active()
                                    && let Some(cmd) = viewer.start_stream()
                                {
                                    commands.push(cmd);
                                }

                                if ui
                                    .select(&mut viewer.resolution_preset, &resolution_options)
                                    .small()
                                    .w(if compact { 84 } else { 94 })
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
                                            ui.badge(format_usp_telemetry_badge(tel))
                                                .success()
                                                .tooltip(format_usp_telemetry_detail(tel));
                                            if win_w >= 860.0 {
                                                ui.text(format_usp_telemetry_secondary(
                                                    tel,
                                                    win_w >= 1060.0,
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
                                        if win_w >= 820.0 {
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
                                        let hidpi = (frame.width as f32)
                                            / (frame.logical_width.max(1) as f32);
                                        if hidpi >= 1.45 {
                                            format!(
                                                "{}×{} · {:.1}×",
                                                frame.width, frame.height, hidpi
                                            )
                                        } else {
                                            format!("{}×{}", frame.width, frame.height)
                                        }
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
    viewer.hover_local_pos = None;
}

fn paint_cursor_overlay(
    p: &mut cpui::Painter<'_>,
    hover_local: Option<(f32, f32)>,
    click_ripple: Option<(f32, f32, f32)>,
    accent: Color,
    accent_fg: Color,
) {
    if let Some((lx, ly)) = hover_local {
        let (w, h) = p.size();
        if lx >= 0.0 && lx <= w && ly >= 0.0 && ly <= h {
            p.rounded(
                Rect::new(lx - 6.0, ly - 6.0, 12.0, 12.0),
                6.0,
                accent_fg.alpha(0.32),
            );
            p.rounded(
                Rect::new(lx - 4.0, ly - 4.0, 8.0, 8.0),
                4.0,
                accent.alpha(0.88),
            );
            p.rounded(Rect::new(lx - 1.5, ly - 1.5, 3.0, 3.0), 1.5, accent_fg);
        }
    }
    if let Some((cx, cy, alpha)) = click_ripple {
        let radius = 6.0 + (1.0 - alpha) * 10.0;
        p.rounded(
            Rect::new(cx - radius, cy - radius, radius * 2.0, radius * 2.0),
            radius,
            accent.alpha(0.45 * alpha),
        );
    }
}

fn handle_frame_surface_pointer(
    ui: &mut Ui<'_>,
    resp: &cpui::Response,
    viewer: &mut RemoteViewerState,
    frame: &DecodedRemoteFrame,
    subtree_scale: f32,
    now: Instant,
    commands: &mut Vec<UiCommand>,
) {
    if !resp.hovered() {
        viewer.hover_coords = None;
        viewer.hover_local_pos = None;
        return;
    }
    ui.set_cursor(CursorIcon::Crosshair);
    let Some(ptr) = ui.pointer() else {
        return;
    };
    let Some((lx, ly, local_x, local_y)) = map_pointer_to_remote_logical(
        ptr,
        resp.rect(),
        subtree_scale,
        frame.logical_width,
        frame.logical_height,
    ) else {
        return;
    };
    viewer.hover_coords = Some((lx, ly));
    viewer.hover_local_pos = Some((local_x, local_y));

    if resp.secondary_clicked() {
        viewer.last_click_feedback = Some((local_x, local_y, now));
        commands.push(UiCommand::RemoteClick {
            target: frame.target.clone(),
            x_px: lx,
            y_px: ly,
            button: Some("right".to_owned()),
            count: Some(1),
        });
        viewer.schedule_post_action_refresh();
    } else if resp.clicked() {
        viewer.last_click_feedback = Some((local_x, local_y, now));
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
    let (draw_w, draw_h) = compute_fitted_surface_size(bw, bh, max_w, max_h, ui.scale_factor());

    // Keep click feedback visible for ~180 ms (aligned with DESIGN.md 150-190 ms motion baseline).
    let now = Instant::now();
    let click_ripple = viewer.last_click_feedback.and_then(|(cx, cy, at)| {
        let elapsed_ms = now.saturating_duration_since(at).as_secs_f32() * 1000.0;
        if elapsed_ms < 180.0 {
            ui.request_repaint_after(Duration::from_millis(16));
            Some((cx, cy, 1.0 - elapsed_ms / 180.0))
        } else {
            None
        }
    });
    if click_ripple.is_none() {
        viewer.last_click_feedback = None;
    }

    let hover_local = viewer.hover_local_pos;
    let accent = ui.theme().accent;
    let accent_fg = ui.theme().accent_foreground;
    let subtree_scale = ui.subtree_scale();
    let alt_text = format!(
        "{} 远端实时画面",
        frame.target.display_label(snap.local_id())
    );

    let mut overlay_resp = None;
    ui.stack().w(draw_w).h(draw_h).children(|ui| {
        ui.image(&frame.bitmap).size(draw_w, draw_h).alt(&alt_text);
        let resp = ui.canvas(draw_w, draw_h).track_pointer().paint(move |p| {
            paint_cursor_overlay(p, hover_local, click_ripple, accent, accent_fg);
        });
        overlay_resp = Some(resp);
    });

    if let Some(resp) = overlay_resp {
        handle_frame_surface_pointer(ui, &resp, viewer, &frame, subtree_scale, now, commands);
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

    fn assert_labels_in_bounds(
        app: &mut impl cpui::App,
        w: f32,
        h: f32,
        scale: f32,
        labels: &[&str],
    ) {
        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let mut surface = cpui::Offscreen::new(w, h, scale).unwrap();
        for _ in 0..3 {
            ctx.frame(&mut surface, app);
        }
        let nodes = ctx.accessibility().nodes;
        for &label in labels {
            let rect = nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label) || n.value() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| {
                    panic!("missing streaming control/telemetry {label:?} at {w}x{h}@{scale}x")
                });
            assert!(
                rect.x0 >= -0.5
                    && rect.x1 <= f64::from(w) + 0.5
                    && rect.y0 >= -0.5
                    && rect.y1 <= f64::from(h) + 0.5,
                "streaming control {label:?} overflowed {w}x{h} bounds: {rect:?}"
            );
        }
    }

    #[test]
    fn usp_streaming_toolbar_telemetry_and_zero_copy_rgba_frame_stay_in_bounds() {
        #[derive(Default)]
        struct ViewerTest(RemoteViewerState);
        impl cpui::App for ViewerTest {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                render_viewer_window(ui, &AppSnapshot::default(), &mut self.0, &mut Vec::new());
            }
        }

        let mut app = ViewerTest::default();
        app.0.select_target(UiTarget::Local);
        assert_eq!(app.0.resolution_preset, StreamResolutionPreset::Native4K);
        let start_cmd = app.0.start_stream().expect("start stream cmd");
        let UiCommand::StartUspStream {
            request_id: req_id,
            target: UiTarget::Local,
            mode: UspStreamMode::HybridAdaptive,
            max_width,
        } = start_cmd
        else {
            panic!("expected StartUspStream(Local, HybridAdaptive, 3840)");
        };
        assert_eq!(max_width, 3840);
        app.0
            .on_usp_started(req_id, 42, &UiTarget::Local, UspStreamMode::HybridAdaptive);

        // Deliver a live pre-converted opaque RGBA8 `Arc<[u8]>` frame directly (zero UI copy).
        let telemetry = StreamTelemetrySnapshot {
            session_id: 42,
            fps: 60.0,
            bitrate_kbps: 4_200,
            rtt_us: 1_200,
            loss_pct: 0.0,
            fec_recovered: 3,
            idle_ratio: 0.25,
            mode_label: "混合自适应".to_owned(),
            frame_prep_us: 240,
            quic_fallback: false,
        };
        let mut rgba_vec = vec![0u8; 160 * 90 * 4];
        for px in rgba_vec.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[0x28, 0x4E, 0xF5, 0xFF]);
        }
        let rgba_arc: Arc<[u8]> = Arc::from(rgba_vec);
        let src_ptr = rgba_arc.as_ptr();
        app.0.on_usp_frame(UspUiFrame {
            request_id: req_id,
            session_id: 42,
            target: UiTarget::Local,
            width: 160,
            height: 90,
            logical_width: 1600,
            logical_height: 900,
            rgba: rgba_arc,
            telemetry: telemetry.clone(),
        });
        assert_eq!(app.0.stream_status, UspStreamStatus::Streaming);
        let stored = app.0.last_frame.as_ref().expect("stored bitmap frame");
        assert_eq!(
            stored.bitmap.rgba().as_ptr(),
            src_ptr,
            "Bitmap::from_rgba must share the exact Arc<[u8]> buffer with ZERO extra copy"
        );

        let expected_badge = format_usp_telemetry_badge(&telemetry);
        assert_eq!(expected_badge, "60 fps · 4.2 Mbps · 1.2 ms");
        let secondary = format_usp_telemetry_secondary(&telemetry, true);
        assert_eq!(secondary, "FEC 3 · 静默 25% · 准备 240 µs");
        let detail = format_usp_telemetry_detail(&telemetry);
        assert!(detail.contains("混合自适应 (UDP)"));
        assert!(detail.contains("FEC 恢复 3"));
        assert!(detail.contains("静默省流 25%"));
        assert!(detail.contains("240 µs"));

        // 1. Compact 640x420 bounds check (including new resolution preset selector).
        assert_labels_in_bounds(
            &mut app,
            640.,
            420.,
            1.,
            &[
                "停止串流",
                "混合自适应",
                "原生 4K",
                expected_badge.as_str(),
                "刷新画面",
                "发送文本",
                "收回焦点",
                "全屏",
            ],
        );

        // 2. Standard 1120x720@2x bounds check: secondary telemetry (FEC, idle, prep) visible.
        assert_labels_in_bounds(
            &mut app,
            1120.,
            720.,
            2.,
            &[
                "停止串流",
                "混合自适应",
                "原生 4K",
                expected_badge.as_str(),
                secondary.as_str(),
                "发送文本",
                "收回焦点",
            ],
        );
    }

    #[test]
    fn hidpi_surface_fitting_pointer_mapping_and_resolution_presets() {
        // Verify all three resolution presets map cleanly.
        assert_eq!(StreamResolutionPreset::Standard1600.max_width(), 1600);
        assert_eq!(StreamResolutionPreset::Qhd2560.max_width(), 2560);
        assert_eq!(StreamResolutionPreset::Native4K.max_width(), 3840);

        let mut viewer = RemoteViewerState::default();
        viewer.select_target(UiTarget::Local);
        for (preset, expected_w) in [
            (StreamResolutionPreset::Standard1600, 1600),
            (StreamResolutionPreset::Qhd2560, 2560),
            (StreamResolutionPreset::Native4K, 3840),
        ] {
            viewer.resolution_preset = preset;
            let UiCommand::StartUspStream { max_width, .. } = viewer.start_stream().unwrap() else {
                panic!("expected StartUspStream");
            };
            assert_eq!(max_width, expected_w);
        }

        // Verify HiDPI surface snapping preserves aspect ratio and never overflows bounds.
        for (bw, bh, scale) in [
            (3024u32, 1964u32, 2.0f32),
            (3440, 1440, 1.5),
            (3840, 2160, 2.0),
        ] {
            let (dw, dh) = compute_fitted_surface_size(bw, bh, 1080.0, 540.0, scale);
            assert!(dw <= 1080.0 && dh <= 540.0);
            let src_ar = (bw as f32) / (bh as f32);
            let dst_ar = dw / dh;
            assert!((src_ar - dst_ar).abs() < 0.02, "{bw}x{bh} -> {dw}x{dh}");
        }

        // Verify pointer mapping across HiDPI Retina logical coordinates (1512x982) & 4K (3840x2160).
        let rect = Rect::new(40.0, 100.0, 1000.0, 650.0);
        let (lx0, ly0, _, _) =
            map_pointer_to_remote_logical((40.0, 100.0), rect, 1.0, 1512, 982).unwrap();
        assert_eq!((lx0, ly0), (0.0, 0.0));

        let (lx_mid, ly_mid, local_x, local_y) =
            map_pointer_to_remote_logical((540.0, 425.0), rect, 1.0, 1512, 982).unwrap();
        assert!((lx_mid - 755.5).abs() < 0.1);
        assert!((ly_mid - 490.5).abs() < 0.1);
        assert!((local_x - 500.0).abs() < 0.1);
        assert!((local_y - 325.0).abs() < 0.1);

        // Right/bottom edge must clamp to `logical_width - 1` x `logical_height - 1` (never OOB).
        let (lx_max, ly_max, _, _) =
            map_pointer_to_remote_logical((1040.0, 750.0), rect, 1.0, 3840, 2160).unwrap();
        assert_eq!((lx_max, ly_max), (3839.0, 2159.0));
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
            rgba: Arc::from(vec![0xFF; 4 * 4 * 4]),
            telemetry: StreamTelemetrySnapshot {
                session_id: 999,
                fps: 30.0,
                bitrate_kbps: 500,
                rtt_us: 800,
                loss_pct: 0.0,
                fec_recovered: 0,
                idle_ratio: 0.0,
                mode_label: "锐利办公".to_owned(),
                frame_prep_us: 15,
                quic_fallback: false,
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
            frame_prep_us: 30,
            quic_fallback: false,
        };
        viewer.on_usp_frame(UspUiFrame {
            request_id: req1,
            session_id: 10,
            target: peer.clone(),
            width: 4,
            height: 4,
            logical_width: 4,
            logical_height: 4,
            rgba: Arc::from(vec![0xAA; 4 * 4 * 4]),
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
            frame_prep_us: 20,
            quic_fallback: true,
        };
        viewer.on_usp_frame(UspUiFrame {
            request_id: req2,
            session_id: 11,
            target: peer,
            width: 4,
            height: 4,
            logical_width: 4,
            logical_height: 4,
            rgba: Arc::from(vec![0xBB; 4 * 4 * 4]),
            telemetry: fresh_tel,
        });
        assert!(viewer.last_frame.is_some());
        assert_eq!(viewer.stream_telemetry.as_ref().unwrap().session_id, 11);
        assert_eq!(
            viewer.stream_telemetry.as_ref().unwrap().transport_label(),
            "QUIC"
        );
    }
}
