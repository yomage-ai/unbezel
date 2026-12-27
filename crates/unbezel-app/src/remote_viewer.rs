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
use unbezel_proto::{ButtonState, KeyCode, MonitorRect, MouseButton, Platform};
use unbezel_runtime::{StreamTelemetrySnapshot, UspStreamMode};

use crate::backend::{ScreenshotFrame, UiCommand, UiTarget, UspUiCursor, UspUiFrame};
use crate::state::{
    AppSnapshot, format_bitrate_kbps, format_bytes, format_prep_us, format_rtt_us,
};

/// Minimum interval between real-time absolute pointer warps (~125 Hz) so UDP/QUIC datagram rate
/// stays smooth without flooding on high-DPI trackpads.
const POINTER_WARP_MIN_INTERVAL: Duration = Duration::from_millis(8);
/// Minimum remote logical pixel movement required to emit a pointer warp when inside the throttle window.
const POINTER_WARP_MIN_DELTA_PX: f32 = 0.5;
/// Canonical logical pixels per 1.0 scroll line unit when translating `cpui` scroll deltas.
const SCROLL_PIXELS_PER_UNIT: f32 = 36.0;

pub(crate) fn viewer_window() -> Window {
    Window::named("unbezel_remote_screen")
}

pub(crate) fn viewer_window_options(target: Option<&UiTarget>, local_id: &str) -> Options {
    let title = match target {
        None => "Unbezel — 远程控制".to_owned(),
        Some(t) => format!("Unbezel 远程控制 — {}", t.display_label(local_id)),
    };
    crate::desktop_window(title)
        .size(1120, 720)
        .min_size(640, 420)
        .centered()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveRefreshRate {
    Manual,
    #[cfg_attr(not(test), allow(dead_code))]
    Fps5,
}

impl LiveRefreshRate {
    pub(crate) const fn interval(self) -> Option<Duration> {
        match self {
            Self::Manual => None,
            Self::Fps5 => Some(Duration::from_millis(200)),
        }
    }

    pub(crate) const fn max_width(self) -> u32 {
        match self {
            Self::Manual => 1600,
            Self::Fps5 => 1280,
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
    pub(crate) display_index: u32,
    pub(crate) logical_origin_x: f32,
    pub(crate) logical_origin_y: f32,
    pub(crate) bytes_len: usize,
    pub(crate) received_at: Instant,
}

/// Cached alpha-blended RGBA8 remote hardware cursor bitmap keyed by 64-bit `shape_id`.
#[derive(Debug, Clone)]
pub(crate) struct CachedCursorShape {
    pub(crate) shape_id: u64,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) hotspot_x: u16,
    pub(crate) hotspot_y: u16,
    pub(crate) bitmap: Bitmap,
}

/// Latest decoupled hardware cursor position & visibility reported by the remote USP sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RemoteCursorState {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) visible: bool,
    pub(crate) shape_id: u64,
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
    if tel.relay_active || tel.quic_fallback {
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
    let audio_part = if tel.audio_active {
        format!(
            " · 音频 {} 帧 (PLC {})",
            tel.audio_frames_rx, tel.audio_plc_frames
        )
    } else {
        String::new()
    };
    let gpu_part = if tel.gpu_zero_copy && tel.gpu_cas_active {
        " · Metal GPU CAS"
    } else if tel.gpu_zero_copy {
        " · GPU 零拷贝"
    } else {
        ""
    };
    format!(
        "{} ({transport}) · {:.1} fps · {} · RTT {} · 丢包 {:.1}% · FEC 恢复 {} · 静默省流 {idle_pct}% · 帧准备 {}{audio_part}{gpu_part}",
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

/// Maps a CPUI window-logical pointer position over the interactive remote frame `rect` into
/// remote virtual-desktop logical coordinates, applying multi-display `(logical_origin_x, logical_origin_y)`.
pub(crate) fn map_frame_pointer_to_desktop(
    pointer: (f32, f32),
    rect: Rect,
    subtree_scale: f32,
    frame: &DecodedRemoteFrame,
) -> Option<(f32, f32, f32, f32)> {
    let (lx, ly, local_x, local_y) = map_pointer_to_remote_logical(
        pointer,
        rect,
        subtree_scale,
        frame.logical_width,
        frame.logical_height,
    )?;
    Some((
        frame.logical_origin_x + lx,
        frame.logical_origin_y + ly,
        local_x,
        local_y,
    ))
}

/// Converts `cpui::Input` scroll pixels (positive down / positive right) into canonical Unbezel
/// remote scroll units (positive up / positive left-to-right matching macOS/Windows injectors).
pub(crate) fn convert_cpui_scroll_to_remote(
    scroll_x: f32,
    scroll_y: f32,
    notched: bool,
) -> Option<(f32, f32)> {
    if !scroll_x.is_finite() || !scroll_y.is_finite() || (scroll_x == 0.0 && scroll_y == 0.0) {
        return None;
    }
    let map_axis = |px: f32, sign: f32| -> f32 {
        if px == 0.0 {
            return 0.0;
        }
        let units = (px * sign) / SCROLL_PIXELS_PER_UNIT;
        if notched {
            units.signum() * units.abs().max(1.0)
        } else {
            units
        }
    };
    let dx = map_axis(scroll_x, 1.0);
    let dy = map_axis(scroll_y, -1.0);
    if dx == 0.0 && dy == 0.0 {
        None
    } else {
        Some((dx, dy))
    }
}

/// State for the dedicated Remote Control & Screen Viewer window.
#[derive(Debug)]
pub(crate) struct RemoteViewerState {
    pub(crate) target: Option<UiTarget>,
    pub(crate) display_index: u32,
    pub(crate) control_enabled: bool,
    pub(crate) relative_pointer_lock: bool,
    pub(crate) kb_passthrough_active: bool,
    pub(crate) kb_passthrough_target: Option<UiTarget>,
    pub(crate) pending_control_release: Vec<UiCommand>,
    pub(crate) drag_left_down: bool,
    pub(crate) drag_middle_down: bool,
    pub(crate) last_pointer_warp_at: Option<Instant>,
    pub(crate) last_pointer_warp_pos: Option<(f32, f32)>,
    pub(crate) bottom_input_focused: bool,
    pub(crate) drop_feedback: Option<(String, Instant)>,
    pub(crate) refresh_rate: LiveRefreshRate,
    pub(crate) stream_mode: UspStreamMode,
    pub(crate) resolution_preset: StreamResolutionPreset,
    pub(crate) stream_status: UspStreamStatus,
    pub(crate) next_stream_request_id: u64,
    pub(crate) active_stream_request_id: u64,
    pub(crate) active_stream_session_id: Option<u64>,
    pub(crate) stream_telemetry: Option<StreamTelemetrySnapshot>,
    pub(crate) audio_enabled: bool,
    pub(crate) audio_muted: bool,
    pub(crate) remote_cursor: Option<RemoteCursorState>,
    pub(crate) cursor_cache: Vec<CachedCursorShape>,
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
            display_index: 0,
            control_enabled: true,
            relative_pointer_lock: false,
            kb_passthrough_active: false,
            kb_passthrough_target: None,
            pending_control_release: Vec::new(),
            drag_left_down: false,
            drag_middle_down: false,
            last_pointer_warp_at: None,
            last_pointer_warp_pos: None,
            bottom_input_focused: false,
            drop_feedback: None,
            refresh_rate: LiveRefreshRate::Manual,
            stream_mode: UspStreamMode::HybridAdaptive,
            resolution_preset: StreamResolutionPreset::Native4K,
            stream_status: UspStreamStatus::Idle,
            next_stream_request_id: 1,
            active_stream_request_id: 0,
            active_stream_session_id: None,
            stream_telemetry: None,
            audio_enabled: true,
            audio_muted: false,
            remote_cursor: None,
            cursor_cache: Vec::new(),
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

    pub(crate) fn is_remote_target(&self) -> bool {
        matches!(self.target, Some(UiTarget::Peer(_)))
    }

    pub(crate) fn is_live_control_active(&self) -> bool {
        self.control_enabled && self.is_remote_target()
    }

    pub(crate) fn take_pending_control_release(&mut self) -> Vec<UiCommand> {
        std::mem::take(&mut self.pending_control_release)
    }

    /// Releases any active OS keyboard passthrough and held mouse buttons immediately, returning
    /// the commands to dispatch to the backend.
    pub(crate) fn release_all_control_now(&mut self) -> Vec<UiCommand> {
        let mut cmds = std::mem::take(&mut self.pending_control_release);
        let release_target = self
            .kb_passthrough_target
            .clone()
            .or_else(|| self.target.clone());
        let (rx, ry) = self.hover_coords.unwrap_or((0.0, 0.0));
        if self.drag_left_down {
            self.drag_left_down = false;
            if let Some(target) = release_target.clone()
                && matches!(target, UiTarget::Peer(_))
            {
                cmds.push(UiCommand::RemoteMouseButton {
                    target,
                    x_px: rx,
                    y_px: ry,
                    button: MouseButton::Left,
                    state: ButtonState::Up,
                });
            }
        }
        if self.drag_middle_down {
            self.drag_middle_down = false;
            if let Some(target) = release_target
                && matches!(target, UiTarget::Peer(_))
            {
                cmds.push(UiCommand::RemoteMouseButton {
                    target,
                    x_px: rx,
                    y_px: ry,
                    button: MouseButton::Middle,
                    state: ButtonState::Up,
                });
            }
        }
        if self.relative_pointer_lock {
            self.relative_pointer_lock = false;
            cmds.push(UiCommand::SetRemoteWindowRelativeLock {
                target: None,
                locked: false,
            });
        }
        if self.kb_passthrough_active || self.kb_passthrough_target.is_some() {
            self.kb_passthrough_active = false;
            self.kb_passthrough_target = None;
            cmds.push(UiCommand::SetRemoteWindowControl {
                target: None,
                keyboard_capture: false,
            });
        }
        self.last_pointer_warp_at = None;
        self.last_pointer_warp_pos = None;
        cmds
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
        self.last_pointer_warp_at = None;
        self.last_pointer_warp_pos = None;
        self.remote_cursor = None;
        self.cursor_cache.clear();
        self.measured_fps = 0.0;
        self.pending_action_refresh_at = None;
        self.stream_telemetry = None;
    }

    /// Starts a 0-RTT USP live stream to the current target in `self.stream_mode` with
    /// `self.resolution_preset.max_width()` and `self.display_index`.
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
        self.remote_cursor = None;
        let enable_audio = self.audio_enabled && matches!(target, UiTarget::Peer(_));
        Some(UiCommand::StartUspStream {
            request_id: req_id,
            target,
            mode: self.stream_mode,
            max_width: self.resolution_preset.max_width(),
            display_index: self.display_index,
            enable_audio,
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
        self.remote_cursor = None;
        was_active.then_some(UiCommand::StopUspStream { session_id: sid })
    }

    pub(crate) fn select_target(&mut self, target: UiTarget) -> Option<UiCommand> {
        if self.target.as_ref() != Some(&target) {
            let release = self.release_all_control_now();
            self.pending_control_release.extend(release);
            let stop_cmd = self.stop_stream();
            self.display_index = 0;
            self.control_enabled = matches!(target, UiTarget::Peer(_));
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
        if !valid && self.target.is_some() {
            let release = self.release_all_control_now();
            self.pending_control_release.extend(release);
            self.target = None;
            let stop_cmd = self.stop_stream();
            self.display_index = 0;
            self.clear_frame_state();
            self.type_input.clear();
            self.refresh_rate = LiveRefreshRate::Manual;
            return stop_cmd;
        }
        // Clamp display_index if the remote monitor count shrank after hot-unplug.
        let monitors = target_monitors_for(snap, self.target.as_ref());
        if !monitors.is_empty() && (self.display_index as usize) >= monitors.len() {
            self.display_index = 0;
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
            display_index: frame.display_index,
            logical_origin_x: frame.logical_origin_x,
            logical_origin_y: frame.logical_origin_y,
            bytes_len,
            received_at: now,
        });
    }

    pub(crate) fn on_usp_cursor(&mut self, cur: UspUiCursor) {
        if self.target.as_ref() != Some(&cur.target)
            || self.stream_status == UspStreamStatus::Idle
            || cur.request_id != self.active_stream_request_id
            || self
                .active_stream_session_id
                .is_some_and(|sid| sid != cur.session_id)
        {
            return;
        }
        if let Some(shape) = cur.shape
            && shape.width > 0
            && shape.height > 0
            && let Some(bitmap) =
                Bitmap::from_rgba(u32::from(shape.width), u32::from(shape.height), shape.rgba)
        {
            if let Some(pos) = self
                .cursor_cache
                .iter()
                .position(|c| c.shape_id == cur.shape_id)
            {
                self.cursor_cache.remove(pos);
            } else if self.cursor_cache.len() >= 16 {
                self.cursor_cache.remove(0);
            }
            self.cursor_cache.push(CachedCursorShape {
                shape_id: cur.shape_id,
                width: shape.width,
                height: shape.height,
                hotspot_x: shape.hotspot_x,
                hotspot_y: shape.hotspot_y,
                bitmap,
            });
        }
        self.remote_cursor = Some(RemoteCursorState {
            x: cur.x,
            y: cur.y,
            visible: cur.visible,
            shape_id: cur.shape_id,
        });
    }

    pub(crate) fn cached_cursor_shape(&self, shape_id: u64) -> Option<&CachedCursorShape> {
        if shape_id == 0 {
            return None;
        }
        self.cursor_cache
            .iter()
            .rev()
            .find(|c| c.shape_id == shape_id)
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
        self.remote_cursor = None;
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
                    display_index: 0,
                    logical_origin_x: 0.0,
                    logical_origin_y: 0.0,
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

fn target_monitors_for<'a>(snap: &'a AppSnapshot, target: Option<&UiTarget>) -> &'a [MonitorRect] {
    match target {
        Some(UiTarget::Local) => &snap.local_monitors,
        Some(UiTarget::Peer(id)) => snap
            .connected_peers
            .iter()
            .find(|p| p.connected && p.device.id.as_str() == id)
            .map_or(&[], |p| p.monitors.as_slice()),
        None => &[],
    }
}

fn target_platform_for(snap: &AppSnapshot, target: Option<&UiTarget>) -> Platform {
    match target {
        Some(UiTarget::Peer(id)) => snap
            .connected_peers
            .iter()
            .find(|p| p.connected && p.device.id.as_str() == id)
            .map_or(Platform::Windows, |p| p.device.platform),
        _ => Platform::MacOs,
    }
}

/// Renders the dedicated independent Remote Control & Screen Viewer window UI.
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
    commands.extend(viewer.take_pending_control_release());
    if let Some(cmd) = viewer.poll_scheduled_capture(ui) {
        commands.push(cmd);
    }

    let now = Instant::now();
    // Handle files dragged & dropped directly into the remote control window.
    let dropped_paths: Vec<String> = ui
        .dropped_files()
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let drop_recipient = match &viewer.target {
        Some(UiTarget::Peer(peer_id)) => snap.file_recipient(peer_id),
        _ => None,
    };
    if !dropped_paths.is_empty()
        && let Some(recipient) = drop_recipient.clone()
    {
        let count = dropped_paths.len();
        let label = UiTarget::Peer(recipient.id.clone())
            .display_label(snap.local_id())
            .to_owned();
        commands.push(UiCommand::SendFiles {
            recipient,
            paths: dropped_paths,
        });
        viewer.drop_feedback = Some((format!("已发送 {count} 个文件到 {label}"), now));
    }
    let file_hover_remote = ui.input().file_hover && drop_recipient.is_some();
    if let Some((_, at)) = viewer.drop_feedback {
        if now.saturating_duration_since(at) > Duration::from_millis(2500) {
            viewer.drop_feedback = None;
        } else {
            ui.request_repaint_after(Duration::from_millis(250));
        }
    }

    let title = match &viewer.target {
        None => "Unbezel — 远程控制".to_owned(),
        Some(t) => format!("Unbezel 远程控制 — {}", t.display_label(snap.local_id())),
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
    let monitors = target_monitors_for(snap, viewer.target.as_ref());
    let display_options: Vec<(u32, String)> = monitors
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            let tag = if idx == 0 {
                format!("主屏 {}×{}", m.width, m.height)
            } else {
                format!("屏{} {}×{}", idx + 1, m.width, m.height)
            };
            (idx as u32, tag)
        })
        .collect();
    let target_platform = target_platform_for(snap, viewer.target.as_ref());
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
                        // Row 1: Target, multi-display picker, live control toggle, hotkeys, manual capture, pin & fullscreen
                        ui.row()
                            .w_fill()
                            .gap(if compact { 6 } else { 8 })
                            .items_center()
                            .children(|ui| {
                                if !compact {
                                    ui.text("设备").text_sm().muted();
                                }
                                let prev_target = viewer.target.clone();
                                if ui
                                    .select(&mut viewer.target, &targets)
                                    .small()
                                    .w(if compact { 140 } else { 180 })
                                    .changed()
                                    && viewer.target != prev_target
                                {
                                    commands.extend(viewer.release_all_control_now());
                                    if let Some(stop_cmd) = viewer.stop_stream() {
                                        commands.push(stop_cmd);
                                    }
                                    viewer.display_index = 0;
                                    viewer.control_enabled = viewer.is_remote_target();
                                    viewer.type_input.clear();
                                    viewer.clear_frame_state();
                                    if viewer.is_remote_target() {
                                        if let Some(cmd) = viewer.start_stream() {
                                            commands.push(cmd);
                                        }
                                    } else if let Some(cmd) = viewer.request_capture(None) {
                                        commands.push(cmd);
                                    }
                                }

                                if display_options.len() >= 2
                                    && ui
                                        .select(&mut viewer.display_index, &display_options)
                                        .small()
                                        .w(if compact { 96 } else { 122 })
                                        .changed()
                                    && viewer.is_usp_active()
                                    && let Some(cmd) = viewer.start_stream()
                                {
                                    commands.push(cmd);
                                }

                                let control_btn = ui
                                    .button(if viewer.is_live_control_active() {
                                        "可控制"
                                    } else {
                                        "仅查看"
                                    })
                                    .small()
                                    .disabled(!viewer.is_remote_target())
                                    .tooltip(if viewer.is_live_control_active() {
                                        "实时键鼠控制已开启（点击切换为只读查看）"
                                    } else {
                                        "仅查看画面，不发送鼠标和键盘事件"
                                    });
                                let control_btn = if viewer.is_live_control_active() {
                                    control_btn.primary()
                                } else {
                                    control_btn.outline()
                                };
                                if control_btn.clicked() {
                                    viewer.control_enabled = !viewer.control_enabled;
                                    if !viewer.control_enabled {
                                        commands.extend(viewer.release_all_control_now());
                                    }
                                }

                                if viewer.is_remote_target() {
                                    let lock_label = if viewer.relative_pointer_lock {
                                        if compact { "锁定" } else { "锁定中" }
                                    } else if compact {
                                        "相对"
                                    } else {
                                        "相对指针"
                                    };
                                    let lock_btn = ui
                                        .button(lock_label)
                                        .small()
                                        .disabled(!viewer.is_live_control_active())
                                        .tooltip(if viewer.relative_pointer_lock {
                                            "相对指针已锁定（原生鼠标增量，双击 Esc 或点击退出）"
                                        } else {
                                            "相对指针锁定模式（适用于 3D/全屏游戏，双击 Esc 退出）"
                                        });
                                    let lock_btn = if viewer.relative_pointer_lock {
                                        lock_btn.primary()
                                    } else {
                                        lock_btn.outline()
                                    };
                                    if lock_btn.clicked() {
                                        let next = !viewer.relative_pointer_lock;
                                        viewer.relative_pointer_lock = next;
                                        commands.push(UiCommand::SetRemoteWindowRelativeLock {
                                            target: if next { viewer.target.clone() } else { None },
                                            locked: next,
                                        });
                                    }
                                }

                                let hotkey_trigger = ui
                                    .button("快捷键")
                                    .outline()
                                    .small()
                                    .disabled(!viewer.is_live_control_active())
                                    .tooltip("向远端发送系统组合键")
                                    .response();
                                ui.dropdown_menu(&hotkey_trigger).children(|ui| {
                                    if let Some(target) = viewer.target.clone() {
                                        let is_mac = target_platform == Platform::MacOs;
                                        let switch_label = if is_mac {
                                            "切换应用 (Cmd+Tab)"
                                        } else {
                                            "切换窗口 (Alt+Tab)"
                                        };
                                        if ui.menu_item(switch_label).clicked() {
                                            commands.push(UiCommand::RemoteHotkey {
                                                target: target.clone(),
                                                modifiers: vec![if is_mac {
                                                    KeyCode::MetaLeft
                                                } else {
                                                    KeyCode::AltLeft
                                                }],
                                                key: KeyCode::Tab,
                                            });
                                        }
                                        let launcher_label = if is_mac {
                                            "聚焦搜索 (Cmd+Space)"
                                        } else {
                                            "开始菜单 (Win)"
                                        };
                                        if ui.menu_item(launcher_label).clicked() {
                                            if is_mac {
                                                commands.push(UiCommand::RemoteHotkey {
                                                    target: target.clone(),
                                                    modifiers: vec![KeyCode::MetaLeft],
                                                    key: KeyCode::Space,
                                                });
                                            } else {
                                                commands.push(UiCommand::RemoteHotkey {
                                                    target: target.clone(),
                                                    modifiers: Vec::new(),
                                                    key: KeyCode::MetaLeft,
                                                });
                                            }
                                        }
                                        let taskmgr_label = if is_mac {
                                            "强制退出 (Cmd+Opt+Esc)"
                                        } else {
                                            "任务管理器 (Ctrl+Shift+Esc)"
                                        };
                                        if ui.menu_item(taskmgr_label).clicked() {
                                            commands.push(UiCommand::RemoteHotkey {
                                                target: target.clone(),
                                                modifiers: if is_mac {
                                                    vec![KeyCode::MetaLeft, KeyCode::AltLeft]
                                                } else {
                                                    vec![KeyCode::ControlLeft, KeyCode::ShiftLeft]
                                                },
                                                key: KeyCode::Escape,
                                            });
                                        }
                                        let lock_label = if is_mac {
                                            "锁定屏幕 (Ctrl+Cmd+Q)"
                                        } else {
                                            "锁定屏幕 (Win+L)"
                                        };
                                        if ui.menu_item(lock_label).clicked() {
                                            commands.push(UiCommand::RemoteHotkey {
                                                target: target.clone(),
                                                modifiers: if is_mac {
                                                    vec![KeyCode::ControlLeft, KeyCode::MetaLeft]
                                                } else {
                                                    vec![KeyCode::MetaLeft]
                                                },
                                                key: if is_mac { KeyCode::KeyQ } else { KeyCode::KeyL },
                                            });
                                        }
                                        if !is_mac && ui.menu_item("安全选项 (Ctrl+Alt+Del)").clicked() {
                                            commands.push(UiCommand::RemoteHotkey {
                                                target: target.clone(),
                                                modifiers: vec![
                                                    KeyCode::ControlLeft,
                                                    KeyCode::AltLeft,
                                                ],
                                                key: KeyCode::Delete,
                                            });
                                        }
                                        if ui.menu_item("释放全部按键").clicked() {
                                            commands.extend(viewer.release_all_control_now());
                                            commands.push(UiCommand::EmergencyEscape);
                                        }
                                    }
                                });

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

                                if viewer.is_remote_target() {
                                    let muted = viewer.audio_muted;
                                    let audio_label = if muted { "静音" } else { "声音" };
                                    let audio_btn = ui
                                        .button(audio_label)
                                        .small()
                                        .tooltip(if muted {
                                            "远端系统音频已静音（点击开启 5ms 低延迟声音）"
                                        } else {
                                            "远端 5ms 系统音频已开启（点击即时静音）"
                                        });
                                    let audio_btn = if muted {
                                        audio_btn.outline()
                                    } else {
                                        audio_btn.primary()
                                    };
                                    if audio_btn.clicked() {
                                        viewer.audio_muted = !viewer.audio_muted;
                                        commands.push(UiCommand::SetUspAudioMuted {
                                            session_id: viewer.active_stream_session_id,
                                            muted: viewer.audio_muted,
                                        });
                                    }
                                }

                                if viewer.kb_passthrough_active && win_w >= 820.0 {
                                    ui.badge("键盘直通")
                                        .primary()
                                        .tooltip("物理按键与快捷键直达远端，双击 Esc 立即释放");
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
                                            if win_w >= 900.0 {
                                                ui.text(format_usp_telemetry_secondary(
                                                    tel,
                                                    win_w >= 1080.0,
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
                                        if win_w >= 840.0 {
                                            ui.text("USP 0-RTT 低延迟远控 · 支持拖入文件")
                                                .text_sm()
                                                .muted()
                                                .truncate();
                                        }
                                    }
                                }

                                ui.spacer();

                                if win_w >= 980.0
                                    && let Some((hx, hy)) = viewer.hover_coords
                                {
                                    ui.badge(format!("({hx:.0}, {hy:.0})")).primary();
                                }

                                if win_w >= 800.0
                                    && let Some(ref frame) = viewer.last_frame
                                {
                                    let meta = if viewer.is_usp_active() {
                                        let hidpi = (frame.width as f32)
                                            / (frame.logical_width.max(1) as f32);
                                        let prefix = if frame.display_index > 0 {
                                            format!("屏{} · ", frame.display_index + 1)
                                        } else {
                                            String::new()
                                        };
                                        if hidpi >= 1.45 {
                                            format!(
                                                "{prefix}{}×{} · {:.1}×",
                                                frame.width, frame.height, hidpi
                                            )
                                        } else {
                                            format!("{prefix}{}×{}", frame.width, frame.height)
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
            let err_h = if viewer.last_error.is_some() || viewer.drop_feedback.is_some() {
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
                if let Some((ref msg, _)) = viewer.drop_feedback {
                    ui.row()
                        .w_fill()
                        .px(12)
                        .py(8)
                        .gap(8)
                        .rounded(10)
                        .bg(Color::hex(0x172554))
                        .border(1, theme.accent)
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::Check)
                                .size(16)
                                .text_color(Color::hex(0x93C5FD));
                            ui.text(msg)
                                .text_sm()
                                .text_color(Color::hex(0xDBEAFE))
                                .w(Sizing::FILL)
                                .truncate();
                        });
                } else if file_hover_remote
                    && let Some(ref target) = viewer.target
                {
                    let tip = format!("松手发送文件到 {}", target.display_label(snap.local_id()));
                    ui.row()
                        .w_fill()
                        .px(12)
                        .py(8)
                        .gap(8)
                        .rounded(10)
                        .bg(Color::hex(0x1E3A8A))
                        .border(1, theme.accent)
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::Upload)
                                .size(16)
                                .text_color(Color::hex(0xBFDBFE));
                            ui.text(&tip)
                                .text_sm()
                                .font_semibold()
                                .text_color(Color::hex(0xEFF6FF))
                                .w(Sizing::FILL)
                                .truncate();
                        });
                }

                render_interactive_frame_surface(
                    ui, snap, viewer, viewport_w, viewport_h, commands,
                );
            });

            ui.separator();

            // Bottom quick IME text input & focus release capsule bar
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
                            .placeholder("本地输入法发送文本，按 Enter 提交（直通模式直接打字即可）")
                            .w(Sizing::FILL)
                            .small()
                            .response();
                        viewer.bottom_input_focused = input_resp.focused();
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
                        if ui.button("收回焦点").outline().small().clicked() {
                            commands.extend(viewer.release_all_control_now());
                            commands.push(UiCommand::EmergencyEscape);
                        }
                    });
                });
        });

    sync_remote_window_keyboard_passthrough(ui, viewer, commands);
}

fn sync_remote_window_keyboard_passthrough(
    ui: &Ui<'_>,
    viewer: &mut RemoteViewerState,
    commands: &mut Vec<UiCommand>,
) {
    let focused = ui.window_focused();
    if !focused && (viewer.drag_left_down || viewer.drag_middle_down || viewer.relative_pointer_lock)
    {
        commands.extend(viewer.release_all_control_now());
    }
    if viewer.relative_pointer_lock && !viewer.is_live_control_active() {
        viewer.relative_pointer_lock = false;
        commands.push(UiCommand::SetRemoteWindowRelativeLock {
            target: None,
            locked: false,
        });
    }
    let want_kb =
        focused && viewer.is_live_control_active() && !viewer.bottom_input_focused;
    let desired_target = if want_kb { viewer.target.clone() } else { None };
    if want_kb != viewer.kb_passthrough_active
        || (want_kb && viewer.kb_passthrough_target != desired_target)
    {
        viewer.kb_passthrough_active = want_kb;
        viewer.kb_passthrough_target.clone_from(&desired_target);
        commands.push(UiCommand::SetRemoteWindowControl {
            target: desired_target,
            keyboard_capture: want_kb,
        });
    }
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

#[derive(Clone, Copy)]
struct SurfacePointerSnapshot {
    pressed: bool,
    released: bool,
    down: bool,
    cancel: bool,
    middle_pressed: bool,
    middle_released: bool,
    middle_down: bool,
    secondary: bool,
    back: bool,
    forward: bool,
    scroll_x: f32,
    scroll_y: f32,
    scroll_notches: bool,
}

impl SurfacePointerSnapshot {
    fn from_ui(ui: &Ui<'_>) -> Self {
        let input = ui.input();
        Self {
            pressed: input.pressed,
            released: input.released,
            down: input.down,
            cancel: input.cancel,
            middle_pressed: input.middle_pressed,
            middle_released: input.middle_released,
            middle_down: input.middle_down,
            secondary: input.secondary,
            back: input.back,
            forward: input.forward,
            scroll_x: input.scroll_x,
            scroll_y: input.scroll,
            scroll_notches: input.scroll_notches,
        }
    }
}

fn push_button_click(
    commands: &mut Vec<UiCommand>,
    target: &UiTarget,
    x_px: f32,
    y_px: f32,
    button: MouseButton,
) {
    commands.push(UiCommand::RemoteMouseButton {
        target: target.clone(),
        x_px,
        y_px,
        button,
        state: ButtonState::Down,
    });
    commands.push(UiCommand::RemoteMouseButton {
        target: target.clone(),
        x_px,
        y_px,
        button,
        state: ButtonState::Up,
    });
}

#[derive(Clone, Copy)]
struct PointerActionCtx {
    snap: SurfacePointerSnapshot,
    hovered: bool,
    secondary_clicked: bool,
    mapped: Option<(f32, f32, f32, f32)>,
    rx: f32,
    ry: f32,
    now: Instant,
}

fn emit_mouse_buttons_and_scroll(
    viewer: &mut RemoteViewerState,
    frame: &DecodedRemoteFrame,
    ctx: PointerActionCtx,
    commands: &mut Vec<UiCommand>,
) {
    let PointerActionCtx {
        snap,
        hovered,
        secondary_clicked,
        mapped,
        rx,
        ry,
        now,
    } = ctx;
    // Left mouse button real-time Down -> Drag -> Up (full drag-and-drop & text selection).
    if hovered && snap.pressed && !viewer.drag_left_down {
        viewer.drag_left_down = true;
        viewer.bottom_input_focused = false;
        if let Some((_, _, lx, ly)) = mapped {
            viewer.last_click_feedback = Some((lx, ly, now));
        }
        commands.push(UiCommand::RemoteMouseButton {
            target: frame.target.clone(),
            x_px: rx,
            y_px: ry,
            button: MouseButton::Left,
            state: ButtonState::Down,
        });
    } else if viewer.drag_left_down && (snap.released || !snap.down || snap.cancel) {
        viewer.drag_left_down = false;
        commands.push(UiCommand::RemoteMouseButton {
            target: frame.target.clone(),
            x_px: rx,
            y_px: ry,
            button: MouseButton::Left,
            state: ButtonState::Up,
        });
        viewer.schedule_post_action_refresh();
    }

    // Middle mouse button real-time Down -> Drag -> Up.
    if hovered && snap.middle_pressed && !viewer.drag_middle_down {
        viewer.drag_middle_down = true;
        commands.push(UiCommand::RemoteMouseButton {
            target: frame.target.clone(),
            x_px: rx,
            y_px: ry,
            button: MouseButton::Middle,
            state: ButtonState::Down,
        });
    } else if viewer.drag_middle_down && (snap.middle_released || !snap.middle_down) {
        viewer.drag_middle_down = false;
        commands.push(UiCommand::RemoteMouseButton {
            target: frame.target.clone(),
            x_px: rx,
            y_px: ry,
            button: MouseButton::Middle,
            state: ButtonState::Up,
        });
        viewer.schedule_post_action_refresh();
    }

    // Secondary (right) click & mouse side buttons (Back / Forward).
    if hovered && (snap.secondary || secondary_clicked) {
        if let Some((_, _, lx, ly)) = mapped {
            viewer.last_click_feedback = Some((lx, ly, now));
        }
        push_button_click(commands, &frame.target, rx, ry, MouseButton::Right);
        viewer.schedule_post_action_refresh();
    }
    if hovered && snap.back {
        push_button_click(commands, &frame.target, rx, ry, MouseButton::Back);
    }
    if hovered && snap.forward {
        push_button_click(commands, &frame.target, rx, ry, MouseButton::Forward);
    }

    // Smooth 2-axis scroll wheel & trackpad scrolling.
    if hovered
        && let Some((sdx, sdy)) =
            convert_cpui_scroll_to_remote(snap.scroll_x, snap.scroll_y, snap.scroll_notches)
    {
        commands.push(UiCommand::RemoteScroll {
            target: frame.target.clone(),
            x_px: rx,
            y_px: ry,
            dx: sdx,
            dy: sdy,
        });
        viewer.schedule_post_action_refresh();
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
    let snap = SurfacePointerSnapshot::from_ui(ui);
    let active_drag = viewer.drag_left_down || viewer.drag_middle_down;
    let hovered = resp.hovered();

    if !hovered && !active_drag {
        viewer.hover_coords = None;
        viewer.hover_local_pos = None;
        return;
    }

    let mapped = ui
        .pointer()
        .and_then(|ptr| map_frame_pointer_to_desktop(ptr, resp.rect(), subtree_scale, frame));

    if let Some((dx, dy, local_x, local_y)) = mapped {
        viewer.hover_coords = Some((dx, dy));
        viewer.hover_local_pos = Some((local_x, local_y));
    } else if !hovered {
        viewer.hover_local_pos = None;
    }

    if !viewer.is_live_control_active() {
        // Read-only / Local preview mode: keep coordinate hover feedback only, release any stale drag.
        if active_drag {
            commands.extend(viewer.release_all_control_now());
        }
        return;
    }

    if hovered {
        ui.set_cursor(CursorIcon::Crosshair);
    }

    let (rx, ry) = mapped
        .map(|(x, y, _, _)| (x, y))
        .or(viewer.hover_coords)
        .unwrap_or((frame.logical_origin_x, frame.logical_origin_y));

    // Real-time continuous pointer warp (hover & drag, throttled to ~125 Hz with sub-pixel dedup).
    let moved_enough = viewer.last_pointer_warp_pos.is_none_or(|(px, py)| {
        (rx - px).abs() >= POINTER_WARP_MIN_DELTA_PX || (ry - py).abs() >= POINTER_WARP_MIN_DELTA_PX
    });
    let throttle_elapsed = viewer
        .last_pointer_warp_at
        .is_none_or(|t| now.saturating_duration_since(t) >= POINTER_WARP_MIN_INTERVAL);
    if mapped.is_some() && moved_enough && (throttle_elapsed || active_drag) {
        viewer.last_pointer_warp_at = Some(now);
        viewer.last_pointer_warp_pos = Some((rx, ry));
        commands.push(UiCommand::RemotePointerMove {
            target: frame.target.clone(),
            x_px: rx,
            y_px: ry,
        });
    }

    emit_mouse_buttons_and_scroll(
        viewer,
        frame,
        PointerActionCtx {
            snap,
            hovered,
            secondary_clicked: resp.secondary_clicked(),
            mapped,
            rx,
            ry,
            now,
        },
        commands,
    );
}

fn render_interactive_frame_surface(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    viewer: &mut RemoteViewerState,
    max_w: f32,
    max_h: f32,
    commands: &mut Vec<UiCommand>,
) {
    if let Some(err) = viewer.last_error.clone() {
        let can_retry = !viewer.is_usp_active() && viewer.target.is_some();
        let mut retry_clicked = false;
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
                ui.text(&err)
                    .text_sm()
                    .text_color(Color::hex(0xFEE2E2))
                    .aria_role(cpui::accesskit::Role::Alert)
                    .aria_label(&err)
                    .tooltip(&err)
                    .w(Sizing::FILL)
                    .truncate();
                if can_retry && ui.button("重试串流").primary().small().clicked() {
                    retry_clicked = true;
                }
            });
        if retry_clicked && let Some(cmd) = viewer.start_stream() {
            commands.push(cmd);
        }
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

    let remote_cursor_draw = viewer.remote_cursor.and_then(|cur| {
        if !cur.visible {
            return None;
        }
        let shape = viewer.cached_cursor_shape(cur.shape_id)?;
        let fw = frame.width.max(1) as f32;
        let fh = frame.height.max(1) as f32;
        let sx = draw_w / fw;
        let sy = draw_h / fh;
        let cursor_scale = sx.min(sy).clamp(0.45, 2.0);
        let cw = (f32::from(shape.width) * cursor_scale).max(8.0);
        let ch = (f32::from(shape.height) * cursor_scale).max(8.0);
        let hx = f32::from(shape.hotspot_x) * cursor_scale;
        let hy = f32::from(shape.hotspot_y) * cursor_scale;
        let cx = ((cur.x as f32) * sx - hx).clamp(-cw * 0.5, draw_w - 4.0);
        let cy = ((cur.y as f32) * sy - hy).clamp(-ch * 0.5, draw_h - 4.0);
        Some((shape.bitmap.clone(), cx, cy, cw, ch))
    });

    let mut overlay_resp = None;
    ui.stack().w(draw_w).h(draw_h).children(|ui| {
        ui.image(&frame.bitmap).size(draw_w, draw_h).alt(&alt_text);
        if let Some((ref bmp, cx, cy, cw, ch)) = remote_cursor_draw {
            ui.container(Style::column().absolute().left(cx).top(cy).w(cw).h(ch))
                .children(|ui| {
                    ui.image(bmp).size(cw, ch);
                });
        }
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
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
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
    #[allow(clippy::too_many_lines)]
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
            display_index,
            enable_audio,
        } = start_cmd
        else {
            panic!("expected StartUspStream(Local, HybridAdaptive, 3840)");
        };
        assert_eq!(max_width, 3840);
        assert_eq!(display_index, 0);
        assert!(!enable_audio, "local self-preview must not request loopback audio");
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
            audio_active: false,
            audio_frames_rx: 0,
            audio_plc_frames: 0,
            relay_active: false,
            gpu_zero_copy: false,
            gpu_cas_active: false,
        };
        let mut rgba_vec = vec![0u8; 160 * 90 * 4];
        rgba_vec
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|px| px.copy_from_slice(&[0x28, 0x4E, 0xF5, 0xFF]));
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
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: rgba_arc,
            telemetry: telemetry.clone(),
        });
        assert_eq!(app.0.stream_status, UspStreamStatus::Streaming);
        assert_eq!(
            app.0.last_frame.as_ref().expect("stored").bitmap.rgba().as_ptr(),
            src_ptr,
            "Bitmap::from_rgba must share Arc<[u8]> with zero extra copy"
        );

        let expected_badge = format_usp_telemetry_badge(&telemetry);
        let secondary = format_usp_telemetry_secondary(&telemetry, true);
        let detail = format_usp_telemetry_detail(&telemetry);
        assert_eq!(expected_badge, "60 fps · 4.2 Mbps · 1.2 ms");
        assert_eq!(secondary, "FEC 3 · 静默 25% · 准备 240 µs");
        assert!(detail.contains("混合自适应 (UDP)") && detail.contains("FEC 恢复 3") && detail.contains("240 µs"));

        // 1. Compact 640x420 and standard 1120x720@2x bounds checks.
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
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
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
                audio_active: false,
                audio_frames_rx: 0,
                audio_plc_frames: 0,
                relay_active: false,
                gpu_zero_copy: false,
                gpu_cas_active: false,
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
    #[allow(clippy::too_many_lines)]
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
            audio_active: false,
            audio_frames_rx: 0,
            audio_plc_frames: 0,
            relay_active: false,
            gpu_zero_copy: false,
            gpu_cas_active: false,
        };
        viewer.on_usp_frame(UspUiFrame {
            request_id: req1,
            session_id: 10,
            target: peer.clone(),
            width: 4,
            height: 4,
            logical_width: 4,
            logical_height: 4,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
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
            audio_active: false,
            audio_frames_rx: 0,
            audio_plc_frames: 0,
            relay_active: false,
            gpu_zero_copy: false,
            gpu_cas_active: false,
        };
        viewer.on_usp_frame(UspUiFrame {
            request_id: req2,
            session_id: 11,
            target: peer,
            width: 4,
            height: 4,
            logical_width: 4,
            logical_height: 4,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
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

    struct RemoteControlTestApp {
        snap: AppSnapshot,
        viewer: RemoteViewerState,
        commands: Vec<UiCommand>,
    }

    impl cpui::App for RemoteControlTestApp {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            render_viewer_window(ui, &self.snap, &mut self.viewer, &mut self.commands);
        }
    }

    fn make_remote_peer_snapshot(
        id: &str,
        platform: Platform,
        monitors: Vec<MonitorRect>,
    ) -> AppSnapshot {
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};
        use unbezel_runtime::HubPeerSnapshot;

        let mut snap = AppSnapshot::default();
        let dev = DeviceInfo::new(
            DeviceId::new(id),
            format!("{id} Desktop"),
            platform,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        snap.connected_peers.push(HubPeerSnapshot {
            device: dev,
            fingerprint: "aa11bb22cc33dd44ee55ff6600112233445566778899aabbccddeeff00112233".into(),
            origin_x_mm: 500.0,
            origin_y_mm: 0.0,
            rtt_ms: 1.5,
            remote_addr: String::new(),
            connected: true,
            generation: 0,
            layout_conflict: false,
            screen_off: false,
            monitors,
        });
        snap
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn remote_control_multi_display_offset_scroll_and_read_only_guard() {
        // 1. Secondary monitor offset mapping: display 1 sits at logical origin (2560, 180).
        let frame = DecodedRemoteFrame {
            target: UiTarget::Peer("win-studio".into()),
            bitmap: Bitmap::from_rgba(160, 90, Arc::<[u8]>::from(vec![0xFF; 160 * 90 * 4]))
                .unwrap(),
            width: 160,
            height: 90,
            logical_width: 1920,
            logical_height: 1080,
            display_index: 1,
            logical_origin_x: 2560.0,
            logical_origin_y: 180.0,
            bytes_len: 160 * 90 * 4,
            received_at: Instant::now(),
        };
        let rect = Rect {
            x: 100.0,
            y: 80.0,
            w: 960.0,
            h: 540.0,
        };
        let (dx, dy, lx, ly) =
            map_frame_pointer_to_desktop((580.0, 350.0), rect, 1.0, &frame).unwrap();
        assert!((dx - (2560.0 + 959.5)).abs() < 1.0, "got dx={dx}");
        assert!((dy - (180.0 + 539.5)).abs() < 1.0, "got dy={dy}");
        assert!((lx - 480.0).abs() < 0.5 && (ly - 270.0).abs() < 0.5);

        // 2. Scroll conversion flips Y sign (cpui down positive -> Unbezel up positive) and promotes notches.
        let (sx, sy) = convert_cpui_scroll_to_remote(36.0, 72.0, false).unwrap();
        assert!((sx - 1.0).abs() < 0.01 && (sy + 2.0).abs() < 0.01);
        let (_, sy_notch) = convert_cpui_scroll_to_remote(0.0, -10.0, true).unwrap();
        assert!((sy_notch - 1.0).abs() < 0.01);
        assert!(convert_cpui_scroll_to_remote(0.0, 0.0, false).is_none());

        // 3. Multi-display selector + live control toolbar fit cleanly at 640x420 and 1120x720.
        let monitors = vec![
            MonitorRect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
            MonitorRect {
                x: 2560,
                y: 180,
                width: 1920,
                height: 1080,
            },
        ];
        let snap = make_remote_peer_snapshot("win-studio", Platform::Windows, monitors);

        let mut app = RemoteControlTestApp {
            snap,
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        app.viewer.select_target(UiTarget::Peer("win-studio".into()));
        app.viewer.display_index = 1;
        let UiCommand::StartUspStream {
            request_id,
            display_index,
            ..
        } = app.viewer.start_stream().unwrap()
        else {
            panic!("expected StartUspStream");
        };
        assert_eq!(display_index, 1);
        app.viewer.on_usp_started(
            request_id,
            55,
            &UiTarget::Peer("win-studio".into()),
            UspStreamMode::HybridAdaptive,
        );
        app.viewer.on_usp_frame(UspUiFrame {
            request_id,
            session_id: 55,
            target: UiTarget::Peer("win-studio".into()),
            width: 160,
            height: 90,
            logical_width: 1920,
            logical_height: 1080,
            display_index: 1,
            logical_origin_x: 2560.0,
            logical_origin_y: 180.0,
            rgba: Arc::from(vec![0x33; 160 * 90 * 4]),
            telemetry: StreamTelemetrySnapshot {
                session_id: 55,
                fps: 60.0,
                bitrate_kbps: 2_800,
                rtt_us: 900,
                loss_pct: 0.0,
                fec_recovered: 0,
                idle_ratio: 0.4,
                mode_label: "混合自适应".to_owned(),
                frame_prep_us: 120,
                quic_fallback: false,
                audio_active: true,
                audio_frames_rx: 200,
                audio_plc_frames: 1,
                relay_active: false,
                gpu_zero_copy: false,
                gpu_cas_active: false,
            },
        });

        assert_labels_in_bounds(
            &mut app,
            640.,
            420.,
            1.,
            &["屏2 1920×1080", "可控制", "快捷键", "停止串流", "收回焦点"],
        );
        assert_labels_in_bounds(
            &mut app,
            1120.,
            720.,
            2.,
            &["屏2 1920×1080", "可控制", "快捷键", "键盘直通", "屏2 · 160×90"],
        );

        // Focused remote window automatically engaged SetRemoteWindowControl(kb=true).
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::SetRemoteWindowControl {
                target: Some(UiTarget::Peer(id)),
                keyboard_capture: true,
            } if id == "win-studio"
        )));

        // Switching to read-only ("仅查看") immediately releases keyboard capture & active drags.
        app.commands.clear();
        app.viewer.drag_left_down = true;
        app.viewer.control_enabled = false;
        let released = app.viewer.release_all_control_now();
        assert!(!app.viewer.drag_left_down);
        assert!(!app.viewer.kb_passthrough_active);
        assert!(released.iter().any(|c| matches!(
            c,
            UiCommand::RemoteMouseButton {
                button: MouseButton::Left,
                state: ButtonState::Up,
                ..
            }
        )));
        assert!(released.iter().any(|c| matches!(
            c,
            UiCommand::SetRemoteWindowControl {
                target: None,
                keyboard_capture: false,
            }
        )));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn remote_control_canvas_pointer_drag_scroll_and_file_drop_dispatch() {
        let snap = make_remote_peer_snapshot("win-peer", Platform::Windows, Vec::new());

        let mut app = RemoteControlTestApp {
            snap,
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        app.viewer.select_target(UiTarget::Peer("win-peer".into()));
        let UiCommand::StartUspStream { request_id, .. } = app.viewer.start_stream().unwrap()
        else {
            panic!("expected StartUspStream");
        };
        app.viewer.on_usp_started(
            request_id,
            77,
            &UiTarget::Peer("win-peer".into()),
            UspStreamMode::HybridAdaptive,
        );
        app.viewer.on_usp_frame(UspUiFrame {
            request_id,
            session_id: 77,
            target: UiTarget::Peer("win-peer".into()),
            width: 320,
            height: 180,
            logical_width: 1920,
            logical_height: 1080,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::from(vec![0x55; 320 * 180 * 4]),
            telemetry: StreamTelemetrySnapshot {
                session_id: 77,
                fps: 60.0,
                bitrate_kbps: 1_500,
                rtt_us: 800,
                loss_pct: 0.0,
                fec_recovered: 0,
                idle_ratio: 0.1,
                mode_label: "混合自适应".to_owned(),
                frame_prep_us: 80,
                quic_fallback: false,
                audio_active: true,
                audio_frames_rx: 120,
                audio_plc_frames: 0,
                relay_active: false,
                gpu_zero_copy: false,
                gpu_cas_active: false,
            },
        });

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(1120., 720., 1.).unwrap();
        for _ in 0..2 {
            ctx.frame(&mut surface, &mut app);
        }
        app.commands.clear();

        // 1. Hover over canvas center -> emits RemotePointerMove.
        ctx.input.pointer = Some((560., 380.));
        ctx.frame(&mut surface, &mut app);
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::RemotePointerMove { target: UiTarget::Peer(id), .. } if id == "win-peer"
        )));

        // 2. Left press -> drag -> release emits Left Down, updated move, Left Up.
        app.commands.clear();
        ctx.input.pointer = Some((560., 380.));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.input.released = false;
        ctx.frame(&mut surface, &mut app);
        assert!(app.viewer.drag_left_down);
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::RemoteMouseButton {
                button: MouseButton::Left,
                state: ButtonState::Down,
                ..
            }
        )));

        app.commands.clear();
        ctx.input.pointer = Some((640., 420.));
        ctx.input.pressed = false;
        ctx.input.down = true;
        ctx.frame(&mut surface, &mut app);
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::RemotePointerMove { .. }
        )));

        app.commands.clear();
        ctx.input.pointer = Some((640., 420.));
        ctx.input.down = false;
        ctx.input.released = true;
        ctx.frame(&mut surface, &mut app);
        assert!(!app.viewer.drag_left_down);
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::RemoteMouseButton {
                button: MouseButton::Left,
                state: ButtonState::Up,
                ..
            }
        )));

        // 3. Smooth scroll over canvas emits RemoteScroll with negated Y.
        app.commands.clear();
        ctx.input.released = false;
        ctx.input.scroll = 72.0;
        ctx.frame(&mut surface, &mut app);
        ctx.input.scroll = 0.0;
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::RemoteScroll { dy, .. } if *dy < -1.5
        )));

        // 4. Drag-and-drop file onto remote control window emits SendFiles with verified FileRecipient.
        app.commands.clear();
        ctx.input.dropped = vec![std::path::PathBuf::from("/tmp/demo-report.pdf")];
        ctx.frame(&mut surface, &mut app);
        ctx.input.dropped.clear();
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::SendFiles { recipient, paths }
                if recipient.id == "win-peer"
                    && !recipient.fingerprint.is_empty()
                    && *paths == ["/tmp/demo-report.pdf"]
        )));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn hardware_cursor_lru_overlay_and_instant_audio_mute_toggle() {
        use crate::backend::UspUiCursorShape;

        let snap = make_remote_peer_snapshot("win-av", Platform::Windows, Vec::new());
        let mut app = RemoteControlTestApp {
            snap,
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        let peer = UiTarget::Peer("win-av".into());
        app.viewer.select_target(peer.clone());
        let UiCommand::StartUspStream {
            request_id,
            enable_audio,
            ..
        } = app.viewer.start_stream().unwrap()
        else {
            panic!("expected StartUspStream");
        };
        assert!(enable_audio, "remote stream must request 5ms audio by default");
        app.viewer
            .on_usp_started(request_id, 91, &peer, UspStreamMode::HybridAdaptive);
        let tel = StreamTelemetrySnapshot {
            session_id: 91,
            fps: 60.0,
            bitrate_kbps: 2_400,
            rtt_us: 750,
            loss_pct: 0.0,
            fec_recovered: 0,
            idle_ratio: 0.2,
            mode_label: "混合自适应".to_owned(),
            frame_prep_us: 90,
            quic_fallback: false,
            audio_active: true,
            audio_frames_rx: 150,
            audio_plc_frames: 2,
            relay_active: false,
            gpu_zero_copy: true,
            gpu_cas_active: true,
        };
        assert!(format_usp_telemetry_detail(&tel).contains("音频 150 帧 (PLC 2)"));
        assert!(format_usp_telemetry_detail(&tel).contains("Metal GPU CAS"));

        app.viewer.on_usp_frame(UspUiFrame {
            request_id,
            session_id: 91,
            target: peer.clone(),
            width: 320,
            height: 180,
            logical_width: 1920,
            logical_height: 1080,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::<[u8]>::from(vec![0x44; 320 * 180 * 4]),
            telemetry: tel,
        });

        // 1. Shape-miss cursor update caches zero-copy RGBA8 Bitmap by shape_id.
        let cursor_rgba = Arc::<[u8]>::from(vec![0xFF; 16 * 16 * 4]);
        let cursor_ptr = cursor_rgba.as_ptr();
        app.viewer.on_usp_cursor(UspUiCursor {
            request_id,
            session_id: 91,
            target: peer.clone(),
            x: 160,
            y: 90,
            visible: true,
            shape_id: 0xABCD_1234,
            shape: Some(UspUiCursorShape {
                width: 16,
                height: 16,
                hotspot_x: 2,
                hotspot_y: 2,
                rgba: cursor_rgba,
            }),
        });
        let cached = app
            .viewer
            .cached_cursor_shape(0xABCD_1234)
            .expect("cached shape");
        assert_eq!(cached.bitmap.rgba().as_ptr(), cursor_ptr);

        // 2. Subsequent 16B move-only update (shape: None) moves cursor while reusing cached Bitmap.
        app.viewer.on_usp_cursor(UspUiCursor {
            request_id,
            session_id: 91,
            target: peer.clone(),
            x: 200,
            y: 120,
            visible: true,
            shape_id: 0xABCD_1234,
            shape: None,
        });
        assert_eq!(
            app.viewer.remote_cursor,
            Some(RemoteCursorState {
                x: 200,
                y: 120,
                visible: true,
                shape_id: 0xABCD_1234,
            })
        );

        // 3. Stale cursor from wrong session is discarded.
        app.viewer.on_usp_cursor(UspUiCursor {
            request_id,
            session_id: 999,
            target: peer,
            x: 5,
            y: 5,
            visible: false,
            shape_id: 0xABCD_1234,
            shape: None,
        });
        assert_eq!(app.viewer.remote_cursor.unwrap().x, 200);

        // 4. Compact 640x420 & 1120x720 bounds check with live cursor overlay + audio mute button.
        assert_labels_in_bounds(
            &mut app,
            640.,
            420.,
            1.,
            &["停止串流", "混合自适应", "原生 4K", "声音", "可控制", "快捷键"],
        );
        assert_labels_in_bounds(
            &mut app,
            1120.,
            720.,
            2.,
            &["停止串流", "声音", "键盘直通", "可控制", "快捷键"],
        );

        // 5. Clicking "声音" immediately emits SetUspAudioMuted(muted: true) without restarting stream.
        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(1120., 720., 1.).unwrap();
        ctx.frame(&mut surface, &mut app);
        app.commands.clear();
        let rect = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("声音"))
            .and_then(|(_, n)| n.bounds())
            .expect("missing 声音 button");
        let cx = rect.x0.midpoint(rect.x1) as f32;
        let cy = rect.y0.midpoint(rect.y1) as f32;
        for down in [false, true, false, false] {
            ctx.input.pointer = Some((cx, cy));
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
        }
        assert!(app.viewer.audio_muted);
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::SetUspAudioMuted {
                session_id: Some(91),
                muted: true,
            }
        )));
        assert!(
            !app.commands
                .iter()
                .any(|c| matches!(c, UiCommand::StartUspStream { .. })),
            "muting audio must never restart the live USP stream"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn relative_pointer_lock_toggle_relay_telemetry_and_compact_bounds() {
        let snap = make_remote_peer_snapshot("win-p3", Platform::Windows, Vec::new());
        let mut app = RemoteControlTestApp {
            snap,
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        let peer = UiTarget::Peer("win-p3".into());
        app.viewer.select_target(peer.clone());
        let UiCommand::StartUspStream { request_id, .. } = app.viewer.start_stream().unwrap()
        else {
            panic!("expected StartUspStream");
        };
        app.viewer
            .on_usp_started(request_id, 108, &peer, UspStreamMode::HybridAdaptive);
        let relay_tel = StreamTelemetrySnapshot {
            session_id: 108,
            fps: 60.0,
            bitrate_kbps: 3_200,
            rtt_us: 18_500,
            loss_pct: 0.0,
            fec_recovered: 1,
            idle_ratio: 0.3,
            mode_label: "混合自适应".to_owned(),
            frame_prep_us: 180,
            quic_fallback: false,
            audio_active: false,
            audio_frames_rx: 0,
            audio_plc_frames: 0,
            relay_active: true,
            gpu_zero_copy: true,
            gpu_cas_active: true,
        };
        assert_eq!(relay_tel.transport_label(), "Relay");
        assert!(format_usp_telemetry_secondary(&relay_tel, true).contains("Relay"));
        assert!(format_usp_telemetry_detail(&relay_tel).contains("(Relay)"));
        assert!(format_usp_telemetry_detail(&relay_tel).contains("Metal GPU CAS"));

        app.viewer.on_usp_frame(UspUiFrame {
            request_id,
            session_id: 108,
            target: peer.clone(),
            width: 320,
            height: 180,
            logical_width: 1920,
            logical_height: 1080,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::<[u8]>::from(vec![0x66; 320 * 180 * 4]),
            telemetry: relay_tel,
        });

        // Verify compact 640x420 and standard 1120x720@2x bounds with relative pointer toggle!
        assert_labels_in_bounds(
            &mut app,
            640.,
            420.,
            1.,
            &["可控制", "相对", "快捷键", "停止串流", "收回焦点"],
        );
        assert_labels_in_bounds(
            &mut app,
            1120.,
            720.,
            2.,
            &["可控制", "相对指针", "快捷键", "停止串流", "收回焦点"],
        );

        // Clicking "相对指针" toggles relative lock ON and emits SetRemoteWindowRelativeLock(true).
        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(1120., 720., 1.).unwrap();
        ctx.frame(&mut surface, &mut app);
        app.commands.clear();
        let rect = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("相对指针"))
            .and_then(|(_, n)| n.bounds())
            .expect("missing 相对指针 button");
        let cx = rect.x0.midpoint(rect.x1) as f32;
        let cy = rect.y0.midpoint(rect.y1) as f32;
        for down in [false, true, false, false] {
            ctx.input.pointer = Some((cx, cy));
            ctx.input.pressed = down && !ctx.input.down;
            ctx.input.released = !down && ctx.input.down;
            ctx.input.down = down;
            ctx.frame(&mut surface, &mut app);
        }
        assert!(app.viewer.relative_pointer_lock);
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::SetRemoteWindowRelativeLock {
                target: Some(UiTarget::Peer(id)),
                locked: true,
            } if id == "win-p3"
        )));

        // Releasing all control unlocks relative pointer lock immediately.
        let released = app.viewer.release_all_control_now();
        assert!(!app.viewer.relative_pointer_lock);
        assert!(released.iter().any(|c| matches!(
            c,
            UiCommand::SetRemoteWindowRelativeLock {
                target: None,
                locked: false,
            }
        )));
    }
}
