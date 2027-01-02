//! Dedicated independent Remote Screen Viewer window and shared remote-display surface widgets.
//!
//! Architecture:
//! - Runs in its own top-level desktop window (`viewer_window()`) and shares all surface fitting,
//!   hardware cursor rendering, pointer/scroll mapping, quality/telemetry popover, hotkeys menu,
//!   and on-demand floating IME input pill with `slide_viewport.rs`.
//! - Supports 0-RTT encrypted USP (`unbezel-stream`) live streaming delivering pre-converted
//!   opaque RGBA8 `Arc<[u8]>` frames zero-copy straight into `cpui::Bitmap::from_rgba` (zero PNG
//!   roundtrip, zero UI-thread pixel copy), alongside seamless stream handoff between full-screen
//!   slide viewport and standalone floating window.
//! - Preserves legacy manual/polling PNG `CaptureScreen` fallback inside the quality popover.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cpui::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use cpui::{
    Align, Bitmap, Color, CursorIcon, IconName, Key, Options, Rect, Side, Sizing, Style, Theme,
    Ui, Window,
};
use unbezel_proto::{
    AgentUiAction, ButtonState, DeviceGlobalAction, KeyCode, MonitorRect, MouseButton, Platform,
    PrivacyCurtainConfig,
};
use unbezel_runtime::{
    FrameSurface, NativeVideoSurfaceHost, RuntimeTrafficSnapshot, StreamTelemetrySnapshot,
    TraceStatus, UspStreamMode, UspViewerPresentation,
};

use crate::a_card_shadow;
use crate::backend::{ScreenshotFrame, UiCommand, UiTarget, UspUiCursor, UspUiFrame};
use crate::state::{
    AppSnapshot, format_bitrate_kbps, format_bytes, format_prep_us, format_rtt_us,
};

/// Minimum interval between real-time absolute pointer warps (~125 Hz) so UDP/QUIC datagram rate
/// stays smooth without flooding on high-DPI trackpads.
const POINTER_WARP_MIN_INTERVAL: Duration = Duration::from_millis(8);
/// A kept picture looks live, so give up if a path switch takes longer than this.
const HELD_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Minimum remote logical pixel movement required to emit a pointer warp when inside the throttle window.
const POINTER_WARP_MIN_DELTA_PX: f32 = 0.5;
/// Canonical logical pixels per 1.0 scroll line unit when translating `cpui` scroll deltas.
const SCROLL_PIXELS_PER_UNIT: f32 = 36.0;
/// Single-row standalone viewer header height (logical px).
pub(crate) const VIEWER_HEADER_HEIGHT: f32 = 46.0;
/// Bottom Android/Phone navigation bar height (logical px) in phone drawers & phone windows.
pub(crate) const PHONE_NAV_BAR_HEIGHT: f32 = 42.0;
/// Default standalone compact phone window width/height (logical px).
pub(crate) const PHONE_WINDOW_DEFAULT_W: f32 = 404.0;
pub(crate) const PHONE_WINDOW_DEFAULT_H: f32 = 820.0;
/// Dark neutral backdrop for full-bleed remote displays.
pub(crate) const STAGE_BACKDROP_HEX: u32 = 0x0F131C;

fn ui_now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Returns `true` when `status` is currently recording and has not passed its `ends_ts_ms` deadline.
pub(crate) fn trace_is_active(status: &TraceStatus) -> bool {
    status.active && (status.ends_ts_ms == 0 || ui_now_epoch_ms() < status.ends_ts_ms)
}

/// Whole seconds remaining in an active trace window (`0` once expired or inactive).
pub(crate) fn trace_remaining_secs(status: &TraceStatus) -> u64 {
    if !status.active {
        return 0;
    }
    if status.ends_ts_ms > 0 {
        status
            .ends_ts_ms
            .saturating_sub(ui_now_epoch_ms())
            .div_ceil(1_000)
    } else {
        status.remaining_ms.div_ceil(1_000)
    }
}

/// Returns `true` for mobile/phone peer platforms that use the compact Phone Drawer / Phone Window
/// presentation rather than a full-monitor desktop slide-in viewport.
pub(crate) const fn is_phone_platform(platform: Platform) -> bool {
    matches!(platform, Platform::Android | Platform::Ios)
}

/// Returns `true` when `target` resolves to a connected phone peer (`Android` / `iOS`).
pub(crate) fn is_phone_target(snap: &AppSnapshot, target: Option<&UiTarget>) -> bool {
    matches!(target, Some(UiTarget::Peer(_)))
        && is_phone_platform(target_platform_for(snap, target))
}

/// Estimates the live display aspect ratio (`width / height`) of a phone peer from its most recent
/// decoded frame or negotiated `DisplaySpec`, clamped to a sane range (`0.42..=2.2`).
pub(crate) fn phone_target_aspect(
    snap: &AppSnapshot,
    target: Option<&UiTarget>,
    last_frame: Option<&DecodedRemoteFrame>,
) -> f32 {
    if let Some(frame) = last_frame
        && frame.width > 0
        && frame.height > 0
    {
        return ((frame.width as f32) / (frame.height as f32)).clamp(0.42, 2.2);
    }
    if let Some(UiTarget::Peer(id)) = target
        && let Some(peer) = snap
            .connected_peers
            .iter()
            .find(|p| p.device.id.as_str() == id)
    {
        let d = peer.device.display;
        if d.pixel_width > 0 && d.pixel_height > 0 {
            return ((d.pixel_width as f32) / (d.pixel_height as f32)).clamp(0.42, 2.2);
        }
    }
    0.46
}

pub(crate) fn viewer_window() -> Window {
    Window::named("unbezel_remote_screen")
}

pub(crate) fn viewer_window_options(
    target: Option<&UiTarget>,
    local_id: &str,
    is_phone: bool,
) -> Options {
    let title = match (target, is_phone) {
        (None, true) => "Unbezel — 手机小窗".to_owned(),
        (Some(t), true) => format!("Unbezel 手机小窗 — {}", t.display_label(local_id)),
        (None, false) => "Unbezel — 远程画面".to_owned(),
        (Some(t), false) => format!("Unbezel 远程画面 — {}", t.display_label(local_id)),
    };
    if is_phone {
        crate::desktop_window(title)
            .size(PHONE_WINDOW_DEFAULT_W, PHONE_WINDOW_DEFAULT_H)
            .min_size(300, 520)
            .always_on_top(true)
            .centered()
    } else {
        let opts = crate::desktop_window(title)
            .size(1120, 720)
            .min_size(640, 420)
            .centered();
        #[cfg(target_os = "macos")]
        let opts = opts.transparent(true);
        opts
    }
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
    Custom(u32),
}

impl StreamResolutionPreset {
    pub(crate) const fn max_width(self) -> u32 {
        match self {
            Self::Standard1600 => 1600,
            Self::Qhd2560 => 2560,
            Self::Native4K => 3840,
            Self::Custom(width) => width,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Standard1600 => "轻量 1600",
            Self::Qhd2560 => "2K 2560",
            Self::Native4K => "原生 4K",
            Self::Custom(_) => "自定义",
        }
    }
}

/// Lifecycle state of an active USP live stream inside a remote viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum UspStreamStatus {
    #[default]
    Idle,
    Starting,
    Streaming,
}

/// Lightweight on-demand connection / remote display wake transition shown inside slide-in or
/// standalone viewer before the first USP frame arrives.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum RemoteTransitionPhase {
    #[default]
    None,
    ConnectingWorkspace,
    WakingDisplay,
    Failed {
        title: String,
        detail: String,
    },
}

impl RemoteTransitionPhase {
    pub(crate) fn is_in_progress(&self) -> bool {
        matches!(self, Self::ConnectingWorkspace | Self::WakingDisplay)
    }

    pub(crate) fn is_failed(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }
}

/// Decoded remote frame held by the viewer or slide viewport.
///
/// Supports either a zero-copy GPU `FrameSurface` (presented directly via native `CALayer` on
/// macOS with lazy cached CPU readback only when a `Bitmap` is explicitly needed for snapshots,
/// switcher thumbnails, or portrait cards) or a pre-decoded opaque RGBA8 `cpui::Bitmap`.
#[derive(Debug, Clone)]
pub(crate) struct DecodedRemoteFrame {
    pub(crate) target: UiTarget,
    bitmap_cache: Arc<OnceLock<Option<Bitmap>>>,
    pub(crate) gpu_surface: Option<Arc<dyn FrameSurface>>,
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

impl DecodedRemoteFrame {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_bitmap(
        target: UiTarget,
        bitmap: Bitmap,
        width: u32,
        height: u32,
        logical_width: u32,
        logical_height: u32,
        display_index: u32,
        logical_origin_x: f32,
        logical_origin_y: f32,
        bytes_len: usize,
        received_at: Instant,
    ) -> Self {
        let cache = OnceLock::new();
        let _ = cache.set(Some(bitmap));
        Self {
            target,
            bitmap_cache: Arc::new(cache),
            gpu_surface: None,
            width,
            height,
            logical_width,
            logical_height,
            display_index,
            logical_origin_x,
            logical_origin_y,
            bytes_len,
            received_at,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_gpu_surface(
        target: UiTarget,
        gpu_surface: Arc<dyn FrameSurface>,
        width: u32,
        height: u32,
        logical_width: u32,
        logical_height: u32,
        display_index: u32,
        logical_origin_x: f32,
        logical_origin_y: f32,
        bytes_len: usize,
        received_at: Instant,
    ) -> Self {
        Self {
            target,
            bitmap_cache: Arc::new(OnceLock::new()),
            gpu_surface: Some(gpu_surface),
            width,
            height,
            logical_width,
            logical_height,
            display_index,
            logical_origin_x,
            logical_origin_y,
            bytes_len,
            received_at,
        }
    }

    /// Returns the CPU `Bitmap` immediately if already materialized (zero readback).
    pub(crate) fn bitmap_if_ready(&self) -> Option<&Bitmap> {
        self.bitmap_cache.get().and_then(Option::as_ref)
    }

    /// Returns a CPU `Bitmap`, lazily reading back from `gpu_surface` once (pre-scaled to
    /// `target_px` via GPU scaling or fast fixed-point CPU scaling when provided) and caching it.
    ///
    /// Restricted to unit tests: production UI rendering and thumbnail refresh paths must never
    /// read back a `gpu_surface` synchronously on the UI thread.
    #[cfg(test)]
    pub(crate) fn resolve_bitmap_for_target(
        &self,
        target_px: Option<(u32, u32)>,
    ) -> Option<Bitmap> {
        self.bitmap_cache
            .get_or_init(|| {
                let surf = self.gpu_surface.as_ref()?;
                if let Some((dst_w, dst_h)) =
                    unbezel_runtime::resolve_viewer_scale_target(self.width, self.height, target_px)
                {
                    let dst_len = (dst_w as usize)
                        .checked_mul(dst_h as usize)?
                        .checked_mul(4)?;
                    let mut dst = vec![0u8; dst_len];
                    if matches!(surf.read_rgba_scaled_into(dst_w, dst_h, &mut dst), Ok(true)) {
                        for px in dst.as_chunks_mut::<4>().0 {
                            px[3] = 0xFF;
                        }
                        return Bitmap::from_rgba(dst_w, dst_h, Arc::<[u8]>::from(dst));
                    }
                    let src = surf.read_rgba().ok()?;
                    let src_expected = (self.width as usize)
                        .checked_mul(self.height as usize)?
                        .checked_mul(4)?;
                    if src.len() == src_expected {
                        unbezel_runtime::scale_rgba_opaque_into(
                            &src,
                            self.width,
                            self.height,
                            &mut dst,
                            dst_w,
                            dst_h,
                        );
                        return Bitmap::from_rgba(dst_w, dst_h, Arc::<[u8]>::from(dst));
                    }
                }
                let rgba = surf.read_rgba().ok()?;
                let expected = (self.width as usize)
                    .checked_mul(self.height as usize)?
                    .checked_mul(4)?;
                if rgba.len() != expected {
                    return None;
                }
                Bitmap::from_rgba(self.width, self.height, Arc::<[u8]>::from(rgba))
            })
            .clone()
    }
}

/// Maximum long-edge physical pixel dimension for background-generated Space Switcher thumbnails.
pub(crate) const SWITCHER_THUMBNAIL_MAX_EDGE: u32 = 384;
/// Minimum interval between GPU-surface Space Switcher thumbnail refreshes.
pub(crate) const SWITCHER_THUMBNAIL_REFRESH_INTERVAL: Duration = Duration::from_secs(3);

/// Computes aspect-preserving thumbnail dimensions capped at [`SWITCHER_THUMBNAIL_MAX_EDGE`].
pub(crate) fn compute_switcher_thumbnail_size(src_w: u32, src_h: u32) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let long = src_w.max(src_h);
    if long <= SWITCHER_THUMBNAIL_MAX_EDGE {
        return Some((src_w, src_h));
    }
    let scale = f64::from(SWITCHER_THUMBNAIL_MAX_EDGE) / f64::from(long);
    let tw = ((f64::from(src_w) * scale).round() as u32).max(1);
    let th = ((f64::from(src_h) * scale).round() as u32).max(1);
    Some((tw, th))
}

struct ThumbnailJob {
    peer_id: String,
    surface: Arc<dyn FrameSurface>,
    src_w: u32,
    src_h: u32,
}

struct ThumbnailWorkerState {
    shutdown: bool,
    pending: Option<ThumbnailJob>,
    completed: Vec<(String, u32, u32, Arc<[u8]>)>,
}

struct ThumbnailWorkerShared {
    state: Mutex<ThumbnailWorkerState>,
    cv: Condvar,
}

/// Single-slot background worker converting/downscaling `gpu_surface` frames into compact Space
/// Switcher thumbnails so the UI thread never blocks on synchronous 4K GPU readback.
pub(crate) struct SwitcherThumbnailWorker {
    shared: Arc<ThumbnailWorkerShared>,
    worker: Option<JoinHandle<()>>,
    last_submitted: HashMap<String, Instant>,
}

impl Default for SwitcherThumbnailWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl SwitcherThumbnailWorker {
    pub(crate) fn new() -> Self {
        Self {
            shared: Arc::new(ThumbnailWorkerShared {
                state: Mutex::new(ThumbnailWorkerState {
                    shutdown: false,
                    pending: None,
                    completed: Vec::new(),
                }),
                cv: Condvar::new(),
            }),
            worker: None,
            last_submitted: HashMap::new(),
        }
    }

    fn ensure_started(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        if let Ok(handle) = std::thread::Builder::new()
            .name("unbezel-thumb-bg".to_owned())
            .spawn(move || Self::worker_loop(&shared))
        {
            self.worker = Some(handle);
        }
    }

    fn worker_loop(shared: &ThumbnailWorkerShared) {
        loop {
            let job = {
                let Ok(mut state) = shared.state.lock() else {
                    return;
                };
                while !state.shutdown && state.pending.is_none() {
                    match shared.cv.wait(state) {
                        Ok(next) => state = next,
                        Err(_) => return,
                    }
                }
                if state.shutdown {
                    return;
                }
                let Some(job) = state.pending.take() else {
                    continue;
                };
                job
            };

            let Some((tw, th)) = compute_switcher_thumbnail_size(job.src_w, job.src_h) else {
                continue;
            };
            let Some(dst_len) = (tw as usize)
                .checked_mul(th as usize)
                .and_then(|p| p.checked_mul(4))
            else {
                continue;
            };
            let mut dst = vec![0u8; dst_len];
            let produced = if matches!(
                job.surface.read_rgba_scaled_into(tw, th, &mut dst),
                Ok(true)
            ) {
                for px in dst.as_chunks_mut::<4>().0 {
                    px[3] = 0xFF;
                }
                true
            } else if let Ok(src) = job.surface.read_rgba() {
                let expected = (job.src_w as usize)
                    .saturating_mul(job.src_h as usize)
                    .saturating_mul(4);
                if src.len() == expected && expected > 0 {
                    unbezel_runtime::scale_rgba_opaque_into(
                        &src, job.src_w, job.src_h, &mut dst, tw, th,
                    );
                    true
                } else {
                    false
                }
            } else {
                false
            };

            if produced {
                let Ok(mut state) = shared.state.lock() else {
                    return;
                };
                state.completed.retain(|(id, _, _, _)| id != &job.peer_id);
                if state.completed.len() >= 16 {
                    state.completed.remove(0);
                }
                state
                    .completed
                    .push((job.peer_id, tw, th, Arc::<[u8]>::from(dst)));
            }
        }
    }

    /// Enqueues a latest-wins background thumbnail readback+downscale job if `min_interval` has
    /// elapsed since the previous submission for `peer_id`. Never blocks on GPU I/O.
    pub(crate) fn submit_if_due(
        &mut self,
        peer_id: &str,
        surface: Arc<dyn FrameSurface>,
        src_w: u32,
        src_h: u32,
        min_interval: Duration,
    ) -> bool {
        if peer_id.trim().is_empty() || src_w == 0 || src_h == 0 {
            return false;
        }
        if self
            .last_submitted
            .get(peer_id)
            .is_some_and(|at| at.elapsed() < min_interval)
        {
            return false;
        }
        self.ensure_started();
        if self.worker.is_none() {
            return false;
        }
        if let Ok(mut state) = self.shared.state.lock() {
            state.pending = Some(ThumbnailJob {
                peer_id: peer_id.to_owned(),
                surface,
                src_w,
                src_h,
            });
            drop(state);
            self.shared.cv.notify_one();
            if self.last_submitted.len() >= 32 && !self.last_submitted.contains_key(peer_id) {
                self.last_submitted.clear();
            }
            self.last_submitted
                .insert(peer_id.to_owned(), Instant::now());
            true
        } else {
            false
        }
    }

    /// Non-blockingly drains completed background thumbnails ready for zero-copy `Bitmap` wrapping.
    pub(crate) fn drain_completed(&self) -> Vec<(String, Bitmap)> {
        let Ok(mut state) = self.shared.state.try_lock() else {
            return Vec::new();
        };
        if state.completed.is_empty() {
            return Vec::new();
        }
        state
            .completed
            .drain(..)
            .filter_map(|(peer_id, w, h, rgba)| {
                Bitmap::from_rgba(w, h, rgba).map(|bmp| (peer_id, bmp))
            })
            .collect()
    }
}

impl Drop for SwitcherThumbnailWorker {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.shutdown = true;
            state.pending = None;
            drop(state);
            self.shared.cv.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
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

/// Formats the compact single-row telemetry pill (`FPS · RTT`, e.g. `60 fps · 1.2 ms`).
pub(crate) fn format_usp_telemetry_compact(tel: &StreamTelemetrySnapshot) -> String {
    format!("{:.0} fps · {}", tel.fps.max(0.0), format_rtt_us(tel.rtt_us))
}

/// Formats the standard USP live telemetry badge (`FPS · 码率 · RTT`).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn format_usp_telemetry_badge(tel: &StreamTelemetrySnapshot) -> String {
    format!(
        "{:.0} fps · {} · {}",
        tel.fps.max(0.0),
        format_bitrate_kbps(tel.bitrate_kbps),
        format_rtt_us(tel.rtt_us)
    )
}

/// Formats secondary live telemetry shown inside the diagnostics popover (transport, loss, FEC,
/// idle ratio, and receiver frame-prep latency).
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

/// Formats a single-line compact latency breakdown HUD for the opt-in live overlay.
pub(crate) fn format_usp_latency_hud(
    tel: &StreamTelemetrySnapshot,
    slide_startup: Option<(u64, u64, bool)>,
) -> String {
    let mut parts = Vec::with_capacity(6);
    parts.push(format!(
        "{} {}",
        tel.transport_label(),
        format_rtt_us(tel.rtt_us)
    ));
    if tel.decode_us > 0 {
        parts.push(format!("解码 {}", format_prep_us(tel.decode_us)));
    }
    if tel.frame_prep_us > 0 {
        parts.push(format!("准备 {}", format_prep_us(tel.frame_prep_us)));
    }
    if tel.frame_interval_us > 0 {
        parts.push(format!("间隔 {}", format_prep_us(tel.frame_interval_us)));
    }
    parts.push(format!("{:.0}fps", tel.fps.max(0.0)));
    if let Some((_, enter_ms, warm)) = slide_startup {
        if warm {
            parts.push("滑启 0ms(预热)".to_owned());
        } else {
            parts.push(format!("滑启 {enter_ms}ms"));
        }
    } else if tel.startup_first_frame_ms > 0 {
        parts.push(format!("首帧 {}ms", tel.startup_first_frame_ms));
    }
    parts.join(" · ")
}

/// Formats cumulative wire bytes for the active USP session and optional lifetime peer total.
pub(crate) fn format_usp_session_traffic_line(
    tel: &StreamTelemetrySnapshot,
    peer_total_bytes: Option<u64>,
) -> Option<String> {
    let session_total = tel.rx_bytes.saturating_add(tel.tx_bytes);
    let peer_total = peer_total_bytes.unwrap_or(0);
    if session_total == 0 && peer_total == 0 {
        return None;
    }
    if session_total == 0 {
        return Some(format!("本机累计流量 {}", format_bytes(peer_total)));
    }
    if peer_total > session_total {
        Some(format!(
            "本次流量 {} (↓{} · ↑{}) · 累计 {}",
            format_bytes(session_total),
            format_bytes(tel.rx_bytes),
            format_bytes(tel.tx_bytes),
            format_bytes(peer_total),
        ))
    } else {
        Some(format!(
            "本次流量 {} (↓{} · ↑{})",
            format_bytes(session_total),
            format_bytes(tel.rx_bytes),
            format_bytes(tel.tx_bytes),
        ))
    }
}

const fn gpu_cas_label() -> &'static str {
    if cfg!(target_os = "windows") {
        "D3D11 GPU CAS"
    } else {
        "Metal GPU CAS"
    }
}

/// Formats full USP telemetry details for hover tooltips & diagnostics summary.
pub(crate) fn format_usp_telemetry_detail(tel: &StreamTelemetrySnapshot) -> String {
    let idle_pct = (tel.idle_ratio.clamp(0.0, 1.0) * 100.0).round() as u32;
    let transport = tel.transport_label();
    let traffic_part = if tel.rx_bytes > 0 || tel.tx_bytes > 0 {
        format!(
            " · 流量 ↓{} ↑{}",
            format_bytes(tel.rx_bytes),
            format_bytes(tel.tx_bytes)
        )
    } else {
        String::new()
    };
    let audio_part = if tel.audio_active {
        format!(
            " · 音频 {} 帧 (PLC {})",
            tel.audio_frames_rx, tel.audio_plc_frames
        )
    } else {
        String::new()
    };
    let gpu_part = if tel.gpu_zero_copy && tel.gpu_cas_active {
        if cfg!(target_os = "windows") {
            " · D3D11 GPU CAS"
        } else {
            " · Metal GPU CAS"
        }
    } else if tel.gpu_zero_copy {
        " · GPU 零拷贝"
    } else {
        ""
    };
    format!(
        "{} ({transport}) · {:.1} fps · {} · RTT {} · 丢包 {:.1}% · FEC 恢复 {} · 静默省流 {idle_pct}% · 帧准备 {}{traffic_part}{audio_part}{gpu_part}",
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

/// Rounds a coordinate in physical pixels half-up, matching `cpui::paint::round_half_up` and
/// `cpui::context::images::drawn_size` so pre-scaled bitmaps hit CPUI's 1:1 blit path without
/// triggering `cpui_render::scale_rgba`.
fn cpui_round_half_up(v: f32) -> f32 {
    let floor = v.floor();
    if v - floor >= 0.5 { floor + 1.0 } else { floor }
}

/// Computes the exact physical pixel dimensions `(width, height)` that `cpui` will blit for a
/// remote frame of logical size `(draw_w, draw_h)` at `scale_factor`, preferring the actual
/// laid-out `Rect` when available so fractional `HiDPI` edge rounding matches `cpui` 1:1.
pub(crate) fn compute_viewer_target_physical_size(
    draw_w: f32,
    draw_h: f32,
    laid_out_rect: Option<Rect>,
    scale_factor: f32,
) -> Option<(u32, u32)> {
    if !draw_w.is_finite() || !draw_h.is_finite() || draw_w < 1.0 || draw_h < 1.0 {
        return None;
    }
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let (px_w, px_h) = if let Some(r) = laid_out_rect
        && r.w > 1.0
        && r.h > 1.0
        && (r.w - draw_w).abs() < 1.0
        && (r.h - draw_h).abs() < 1.0
    {
        let span = |from: f32, to: f32| {
            (cpui_round_half_up(to * scale) - cpui_round_half_up(from * scale)).max(0.0) as u32
        };
        (span(r.x, r.x + r.w), span(r.y, r.y + r.h))
    } else {
        (
            (draw_w * scale).round().max(1.0) as u32,
            (draw_h * scale).round().max(1.0) as u32,
        )
    };
    if px_w == 0 || px_h == 0 {
        None
    } else {
        Some((px_w.clamp(16, 7680), px_h.clamp(16, 7680)))
    }
}

/// Estimates the remote target display's native pixel resolution before frame 0 arrives so the
/// USP receiver worker can pre-scale even the first frame on non-native-GPU-layer platforms.
fn estimate_target_display_pixels(
    snap: &AppSnapshot,
    target: Option<&UiTarget>,
    display_index: u32,
) -> Option<(u32, u32)> {
    let monitors = target_monitors_for(snap, target);
    if let Some(m) = monitors
        .get(display_index as usize)
        .or_else(|| monitors.first())
        && m.width > 0
        && m.height > 0
    {
        return Some((m.width, m.height));
    }
    match target {
        Some(UiTarget::Peer(id)) => snap
            .connected_peers
            .iter()
            .find(|p| p.device.id.as_str() == id)
            .and_then(|p| {
                let d = p.device.display;
                (d.pixel_width > 0 && d.pixel_height > 0).then_some((d.pixel_width, d.pixel_height))
            }),
        Some(UiTarget::Local) => snap.local_device.as_ref().and_then(|d| {
            let disp = d.display;
            (disp.pixel_width > 0 && disp.pixel_height > 0)
                .then_some((disp.pixel_width, disp.pixel_height))
        }),
        None => None,
    }
}

/// Returns `true` when a portrait/mobile remote display (`h > w`, aspect `< 0.85`) is shown inside a
/// landscape host viewport, so we can frame it in a sleek rounded phone card instead of black bars.
pub(crate) fn is_portrait_frame_on_landscape_host(
    frame_w: u32,
    frame_h: u32,
    host_w: f32,
    host_h: f32,
) -> bool {
    if frame_w == 0 || frame_h == 0 || host_w <= 1.0 || host_h <= 1.0 {
        return false;
    }
    let frame_ar = (frame_w as f32) / (frame_h as f32);
    let host_ar = host_w / host_h;
    frame_ar < 0.85 && host_ar > 1.15
}

/// Computes the fitted inner screen size for a centered rounded portrait phone card.
pub(crate) fn compute_portrait_card_size(
    frame_w: u32,
    frame_h: u32,
    host_w: f32,
    host_h: f32,
    scale_factor: f32,
) -> (f32, f32) {
    let margin_y = (host_h * 0.075).clamp(24.0, 64.0);
    let max_h = (host_h - margin_y * 2.0 - 24.0).max(160.0);
    let max_w = (host_w * 0.48).clamp(160.0, 560.0);
    compute_fitted_surface_size(frame_w, frame_h, max_w, max_h, scale_factor)
}

/// Returns whether the synthetic cobalt dot & click ripple should be drawn over the remote surface.
///
/// When a remote hardware cursor bitmap is actively rendered and live control is enabled, we
/// suppress the synthetic dot/crosshair overlay to eliminate triple-cursor clutter. On touch
/// targets or fallback captures without a remote hardware cursor, the synthetic feedback stays on.
pub(crate) const fn should_draw_synthetic_cursor(
    has_remote_hw_cursor: bool,
    live_control: bool,
) -> bool {
    !(has_remote_hw_cursor && live_control)
}

/// Computes the scaled bitmap & top-left draw rect of the remote hardware cursor (if visible & cached).
pub(crate) fn compute_remote_cursor_draw(
    viewer: &RemoteViewerState,
    frame: &DecodedRemoteFrame,
    draw_w: f32,
    draw_h: f32,
) -> Option<(Bitmap, f32, f32, f32, f32)> {
    let cur = viewer.remote_cursor?;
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

/// State for the dedicated Remote Control & Screen Viewer window (also embedded by `SlideViewportState`).
#[derive(Debug)]
pub(crate) struct RemoteViewerState {
    pub(crate) target: Option<UiTarget>,
    pub(crate) display_index: u32,
    pub(crate) control_enabled: bool,
    pub(crate) control_suspended_by_stop: bool,
    pub(crate) relative_pointer_lock: bool,
    pub(crate) kb_passthrough_active: bool,
    pub(crate) kb_passthrough_target: Option<UiTarget>,
    pub(crate) pending_control_release: Vec<UiCommand>,
    pub(crate) drag_left_down: bool,
    drag_out_requested: bool,
    drop_peer: Option<(crate::state::FileRecipient, u64, bool)>,
    pub(crate) drag_middle_down: bool,
    pub(crate) last_pointer_warp_at: Option<Instant>,
    pub(crate) last_pointer_warp_pos: Option<(f32, f32)>,
    pub(crate) bottom_input_focused: bool,
    pub(crate) ime_open: bool,
    pub(crate) ime_just_opened: bool,
    pub(crate) popover_open: bool,
    pub(crate) hotkeys_open: bool,
    pub(crate) auto_stream_pending: bool,
    pub(crate) drop_feedback: Option<(String, Instant)>,
    pub(crate) refresh_rate: LiveRefreshRate,
    pub(crate) stream_mode: UspStreamMode,
    pub(crate) resolution_preset: StreamResolutionPreset,
    pub(crate) stream_status: UspStreamStatus,
    pub(crate) next_stream_request_id: u64,
    pub(crate) active_stream_request_id: u64,
    pub(crate) active_stream_session_id: Option<u64>,
    /// Negotiated video pixel resolution announced by `UspStreamStarted` before frame 0 arrives,
    /// keeping pre-first-frame `CpuScaled` sizing aligned with the actual encoded stream aspect
    /// ratio instead of bouncing 1px between logical display dims and even-rounded codec dims.
    pub(crate) accepted_stream_dims: Option<(u32, u32)>,
    pub(crate) stream_telemetry: Option<StreamTelemetrySnapshot>,
    pub(crate) latency_hud_enabled: bool,
    pub(crate) trace_status: TraceStatus,
    pub(crate) traffic_summary: RuntimeTrafficSnapshot,
    /// `(edge_to_enter_ms, enter_to_first_frame_ms, had_prewarm_frame)` from the most recent slide-in.
    pub(crate) last_slide_startup_ms: Option<(u64, u64, bool)>,
    pub(crate) audio_enabled: bool,
    pub(crate) audio_muted: bool,
    pub(crate) user_muted_override: bool,
    pub(crate) transition_phase: RemoteTransitionPhase,
    pub(crate) adaptive_resolution_enabled: bool,
    /// Tracks `(peer_id, display_index, session_id)` for which adaptive display profile negotiation
    /// has already been emitted so remembered `adaptive_resolution_peers` auto-apply once on stream
    /// readiness without re-sending every frame.
    pub(crate) applied_adaptive_profile_key: Option<(String, u32, u64)>,
    pub(crate) remote_privacy_curtain_active: bool,
    pub(crate) remote_lock_on_disconnect: bool,
    pub(crate) pending_handoff_to_slide: bool,
    pub(crate) pending_demote_to_physical: bool,
    pub(crate) pending_return_to_local: bool,
    pub(crate) pending_retry_connect: bool,
    pub(crate) esc_last_pressed_at: Option<Instant>,
    pub(crate) remote_cursor: Option<RemoteCursorState>,
    pub(crate) cursor_cache: Vec<CachedCursorShape>,
    pub(crate) auto_refresh_after_action: bool,
    pub(crate) always_on_top: bool,
    pub(crate) fullscreen: bool,
    pub(crate) last_window_is_phone: Option<bool>,
    pub(crate) type_input: String,
    pub(crate) in_flight: bool,
    pub(crate) next_request_id: u64,
    pub(crate) active_request_id: u64,
    pub(crate) last_request_at: Option<Instant>,
    pub(crate) pending_action_refresh_at: Option<Instant>,
    pub(crate) last_frame: Option<DecodedRemoteFrame>,
    /// Last materialized CPU `Bitmap` retained across 1-frame transitions out of native GPU layer
    /// presentation (e.g. slide animation, portrait card, or native layer loss) so the UI thread
    /// never stalls on synchronous GPU readback while the background receiver delivers CPU RGBA.
    pub(crate) last_cpu_bitmap: Option<Bitmap>,
    /// Set while `last_frame` bridges a path switch until the next stream's first frame.
    held_frame_since: Option<Instant>,
    /// Minimum monotonic hub pre-warm request ID accepted while awaiting a deferred hub-initiated
    /// stream (e.g. dormant WAN slide-in or tests injecting the legacy sentinel), preventing
    /// delayed stops from older pre-warm attempts from clearing this `Starting` attempt.
    pub(crate) awaiting_hub_prewarm_min_request_id: Option<u64>,
    /// Highest hub-initiated pre-warm request ID already finished/stopped on this viewer.
    pub(crate) last_finished_hub_prewarm_request_id: u64,
    pub(crate) last_error: Option<String>,
    pub(crate) hover_coords: Option<(f32, f32)>,
    pub(crate) hover_local_pos: Option<(f32, f32)>,
    pub(crate) last_click_feedback: Option<(f32, f32, Instant)>,
    pub(crate) measured_fps: f32,
    /// `(peer_id, notice_message, uipi_blocked_count)` when controlling a Windows peer whose
    /// elevated input helper is not active (so clicks on Administrator windows are dropped by UIPI).
    pub(crate) peer_uipi_warning: Option<(String, String, u64)>,
    /// `(peer_id, dismissed_at_count)` so dismissing the banner stays quiet unless new UIPI blocks occur.
    pub(crate) peer_uipi_dismissed: Option<(String, u64)>,
    pub(crate) peer_uipi_last_probe: Option<(String, Instant)>,
    /// Globally unique ownership token scoping runtime presentation-mode writes/clears to this
    /// active stream attempt so stale stops from an earlier session never clear a newer viewer.
    pub(crate) viewer_presentation_owner: Option<u64>,
    /// Last explicit viewer presentation mode published to the USP receiver worker.
    pub(crate) reported_viewer_presentation: Option<UspViewerPresentation>,
    /// Last physical draw pixel size reported to the USP receiver worker for off-UI-thread scaling.
    pub(crate) reported_viewer_target_px: Option<(u32, u32)>,
    /// Set when native GPU compositor (`NativeVideoSurfaceHost`: macOS `CALayer` / Windows
    /// `DirectComposition`) creation or `sync_surface` fails so subsequent frames immediately
    /// switch to off-UI-thread CPU RGBA presentation.
    pub(crate) native_gpu_layer_failed: bool,
    /// Cross-platform zero-copy GPU surface host (macOS `CALayer` / Windows `DirectComposition`).
    native_video_layer: Option<NativeVideoSurfaceHost>,
}

impl Default for RemoteViewerState {
    fn default() -> Self {
        Self {
            target: None,
            display_index: 0,
            control_enabled: true,
            control_suspended_by_stop: false,
            relative_pointer_lock: false,
            kb_passthrough_active: false,
            kb_passthrough_target: None,
            pending_control_release: Vec::new(),
            drag_left_down: false,
            drag_out_requested: false,
            drop_peer: None,
            drag_middle_down: false,
            last_pointer_warp_at: None,
            last_pointer_warp_pos: None,
            bottom_input_focused: false,
            ime_open: false,
            ime_just_opened: false,
            popover_open: false,
            hotkeys_open: false,
            auto_stream_pending: false,
            drop_feedback: None,
            refresh_rate: LiveRefreshRate::Manual,
            stream_mode: UspStreamMode::HybridAdaptive,
            resolution_preset: StreamResolutionPreset::Native4K,
            stream_status: UspStreamStatus::Idle,
            next_stream_request_id: 1,
            active_stream_request_id: 0,
            active_stream_session_id: None,
            accepted_stream_dims: None,
            stream_telemetry: None,
            latency_hud_enabled: false,
            trace_status: TraceStatus::default(),
            traffic_summary: RuntimeTrafficSnapshot::default(),
            last_slide_startup_ms: None,
            audio_enabled: true,
            audio_muted: false,
            user_muted_override: false,
            transition_phase: RemoteTransitionPhase::None,
            adaptive_resolution_enabled: false,
            applied_adaptive_profile_key: None,
            remote_privacy_curtain_active: false,
            remote_lock_on_disconnect: false,
            pending_handoff_to_slide: false,
            pending_demote_to_physical: false,
            pending_return_to_local: false,
            pending_retry_connect: false,
            esc_last_pressed_at: None,
            remote_cursor: None,
            cursor_cache: Vec::new(),
            auto_refresh_after_action: true,
            always_on_top: false,
            fullscreen: false,
            last_window_is_phone: None,
            type_input: String::new(),
            in_flight: false,
            next_request_id: 1,
            active_request_id: 0,
            last_request_at: None,
            pending_action_refresh_at: None,
            last_frame: None,
            last_cpu_bitmap: None,
            held_frame_since: None,
            awaiting_hub_prewarm_min_request_id: None,
            last_finished_hub_prewarm_request_id: 0,
            last_error: None,
            hover_coords: None,
            hover_local_pos: None,
            last_click_feedback: None,
            measured_fps: 0.0,
            peer_uipi_warning: None,
            peer_uipi_dismissed: None,
            peer_uipi_last_probe: None,
            viewer_presentation_owner: None,
            reported_viewer_presentation: None,
            reported_viewer_target_px: None,
            native_gpu_layer_failed: false,
            native_video_layer: None,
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
        self.control_enabled
            && self.is_remote_target()
            && self.last_error.is_none()
            && !self.control_suspended_by_stop
            && self.held_frame_since.is_none()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn has_active_remote_hw_cursor(&self) -> bool {
        self.remote_cursor
            .is_some_and(|cur| cur.visible && self.cached_cursor_shape(cur.shape_id).is_some())
    }

    pub(crate) fn toggle_ime(&mut self) {
        self.ime_open = !self.ime_open;
        if self.ime_open {
            self.ime_just_opened = true;
        } else {
            self.bottom_input_focused = false;
            self.ime_just_opened = false;
        }
    }

    pub(crate) fn take_pending_control_release(&mut self) -> Vec<UiCommand> {
        std::mem::take(&mut self.pending_control_release)
    }

    /// Seamlessly transfers an active USP stream session, decoded frame, hardware cursor cache,
    /// and playback settings to `dst` without stopping or reconnecting the underlying stream.
    ///
    /// Releases transient input holds on `self` and stops any previous unrelated stream on `dst`.
    pub(crate) fn handoff_stream_to(&mut self, dst: &mut Self) -> Vec<UiCommand> {
        let mut cmds = self.release_all_control_now();
        cmds.extend(dst.release_all_control_now());
        // Stop any stale unrelated session (established or starting) on `dst` before adopting
        // `self`'s live stream. Never emit wildcard `StopUspStream { session_id: None }` or cancel
        // the same target `self` is handing off!
        let same_session = dst.active_stream_session_id.is_some()
            && dst.active_stream_session_id == self.active_stream_session_id;
        let same_target = dst.target.is_some() && dst.target == self.target;
        if !same_session
            && let Some(stop_cmd) = dst.stop_stream()
        {
            match stop_cmd {
                UiCommand::StopUspStream { session_id: Some(_) } => cmds.push(stop_cmd),
                UiCommand::StopUspStreamForPeer { .. } if !same_target => cmds.push(stop_cmd),
                _ => {}
            }
        }

        dst.target = self.target.take();
        dst.display_index = self.display_index;
        dst.control_enabled = self.control_enabled;
        dst.stream_mode = self.stream_mode;
        dst.resolution_preset = self.resolution_preset;
        dst.stream_status = self.stream_status;
        dst.next_stream_request_id = dst.next_stream_request_id.max(self.next_stream_request_id);
        dst.active_stream_request_id = self.active_stream_request_id;
        dst.active_stream_session_id = self.active_stream_session_id.take();
        dst.accepted_stream_dims = self.accepted_stream_dims.take();
        dst.stream_telemetry = self.stream_telemetry.take();
        dst.latency_hud_enabled = self.latency_hud_enabled;
        dst.trace_status = self.trace_status.clone();
        dst.last_slide_startup_ms = self.last_slide_startup_ms;
        dst.audio_enabled = self.audio_enabled;
        dst.audio_muted = self.audio_muted;
        dst.user_muted_override = self.user_muted_override;
        dst.transition_phase = std::mem::take(&mut self.transition_phase);
        dst.adaptive_resolution_enabled = self.adaptive_resolution_enabled;
        // Clear applied key on viewport handoff so the destination viewport (e.g. standalone
        // window vs full-display slide) negotiates its own logical dimensions cleanly.
        dst.applied_adaptive_profile_key = None;
        self.applied_adaptive_profile_key = None;
        dst.remote_privacy_curtain_active = self.remote_privacy_curtain_active;
        dst.remote_lock_on_disconnect = self.remote_lock_on_disconnect;
        dst.remote_cursor = self.remote_cursor.take();
        dst.cursor_cache = std::mem::take(&mut self.cursor_cache);
        dst.last_frame = self.last_frame.take();
        dst.last_cpu_bitmap = self.last_cpu_bitmap.take();
        dst.held_frame_since = self.held_frame_since.take();
        dst.awaiting_hub_prewarm_min_request_id = self.awaiting_hub_prewarm_min_request_id.take();
        dst.last_finished_hub_prewarm_request_id = dst
            .last_finished_hub_prewarm_request_id
            .max(self.last_finished_hub_prewarm_request_id);
        dst.last_error = self.last_error.take();
        dst.measured_fps = self.measured_fps;
        dst.peer_uipi_warning = self.peer_uipi_warning.take();
        dst.peer_uipi_dismissed = self.peer_uipi_dismissed.take();
        dst.peer_uipi_last_probe = self.peer_uipi_last_probe.take();
        dst.auto_stream_pending = false;
        dst.ime_open = false;
        dst.ime_just_opened = false;
        dst.bottom_input_focused = false;
        dst.popover_open = false;
        dst.hotkeys_open = false;

        // Clear source state cleanly without emitting `StopUspStream`.
        self.stream_status = UspStreamStatus::Idle;
        self.active_stream_request_id = self.next_stream_request_id;
        self.next_stream_request_id = self.next_stream_request_id.saturating_add(1);
        self.auto_stream_pending = false;
        self.ime_open = false;
        self.ime_just_opened = false;
        self.bottom_input_focused = false;
        self.popover_open = false;
        self.hotkeys_open = false;
        self.clear_frame_state();
        dst.clear_usp_viewer_presentation();
        dst.native_gpu_layer_failed = false;
        cmds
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

    /// Clears local control-tracking flags without emitting `SetRemoteWindowControl { target: None }`
    /// (`FocusLeave`) or synthetic mouse-up commands. Used during lossless `"放回原屏"` demotion,
    /// where `DeskEngine::handle_demote_slide_to_physical` atomically releases held inputs while
    /// preserving the remote physical control lease intact.
    pub(crate) fn clear_local_control_tracking_without_focus_leave(&mut self) {
        self.pending_control_release.clear();
        self.drag_left_down = false;
        self.drag_middle_down = false;
        self.relative_pointer_lock = false;
        self.kb_passthrough_active = false;
        self.kb_passthrough_target = None;
        self.last_pointer_warp_at = None;
        self.last_pointer_warp_pos = None;
    }

    /// Publishes an explicit receiver presentation mode (`NativeGpuLayer` or `CpuScaled`) under
    /// this viewer's unique owner token, or clears ONLY this viewer's ownership when `None`.
    pub(crate) fn sync_usp_viewer_presentation(
        &mut self,
        presentation: Option<UspViewerPresentation>,
    ) {
        let Some(pres) = presentation else {
            self.clear_usp_viewer_presentation();
            return;
        };
        #[cfg(test)]
        let _test_guard = acquire_viewer_presentation_test_sync();
        let target_px = match pres {
            UspViewerPresentation::NativeGpuLayer => None,
            UspViewerPresentation::CpuScaled { width, height } => Some((width, height)),
        };
        let owner = *self
            .viewer_presentation_owner
            .get_or_insert_with(unbezel_runtime::allocate_usp_viewer_presentation_owner);
        if let Some(session_id) = self.active_stream_session_id
            && unbezel_runtime::usp_viewer_presentation_for_session(session_id) != Some(pres)
        {
            unbezel_runtime::set_usp_viewer_presentation_for_session(session_id, pres);
        }
        if self.reported_viewer_presentation != Some(pres)
            || unbezel_runtime::usp_viewer_presentation() != Some(pres)
        {
            self.reported_viewer_presentation = Some(pres);
            self.reported_viewer_target_px = target_px;
            unbezel_runtime::set_usp_viewer_presentation_for_owner(owner, pres);
        }
    }

    /// Clears runtime viewer presentation state only if this viewer still holds the active owner token.
    pub(crate) fn clear_usp_viewer_presentation(&mut self) {
        #[cfg(test)]
        let _test_guard = acquire_viewer_presentation_test_sync();
        if let Some(session_id) = self.active_stream_session_id {
            unbezel_runtime::clear_usp_viewer_presentation_for_session(session_id);
        }
        if let Some(owner) = self.viewer_presentation_owner.take() {
            unbezel_runtime::clear_usp_viewer_presentation_for_owner(owner);
        }
        self.reported_viewer_presentation = None;
        self.reported_viewer_target_px = None;
    }

    pub(crate) fn clear_frame_state(&mut self) {
        self.hide_native_video_layer();
        self.clear_usp_viewer_presentation();
        self.native_gpu_layer_failed = false;
        self.in_flight = false;
        self.active_request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.drop_frame();
        self.record_finished_hub_prewarm_request_id();
        self.awaiting_hub_prewarm_min_request_id = None;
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
        self.peer_uipi_warning = None;
        self.peer_uipi_last_probe = None;
    }

    /// Periodically probes a controlled Windows peer's elevated input status (read-only) so we can
    /// warn the viewer proactively if Windows UIPI is blocking clicks on Administrator windows.
    pub(crate) fn maybe_probe_windows_elevated(
        &mut self,
        snap: &AppSnapshot,
        now: Instant,
    ) -> Option<UiCommand> {
        if !self.is_live_control_active() {
            return None;
        }
        let Some(UiTarget::Peer(peer_id)) = self.target.as_ref() else {
            return None;
        };
        let is_windows = snap
            .connected_peers
            .iter()
            .any(|p| p.connected && p.device.id.as_str() == peer_id && p.device.platform == Platform::Windows);
        if !is_windows {
            self.peer_uipi_warning = None;
            return None;
        }
        let due = self.peer_uipi_last_probe.as_ref().is_none_or(|(id, at)| {
            id != peer_id || now.saturating_duration_since(*at) >= Duration::from_secs(15)
        });
        if !due {
            return None;
        }
        self.peer_uipi_last_probe = Some((peer_id.clone(), now));
        Some(UiCommand::ProbePeerElevatedInput {
            device_id: peer_id.clone(),
        })
    }

    pub(crate) fn on_peer_elevated_input_status(
        &mut self,
        device_id: &str,
        supported: bool,
        helper_connected: bool,
        process_elevated: bool,
        uipi_blocked_count: u64,
    ) {
        let matches_target = matches!(self.target.as_ref(), Some(UiTarget::Peer(id)) if id == device_id);
        if !matches_target {
            return;
        }
        if !supported || helper_connected || process_elevated {
            self.peer_uipi_warning = None;
            return;
        }
        let msg = if uipi_blocked_count > 0 {
            format!(
                "对方 Windows 管理员窗口拦截了点击（{uipi_blocked_count} 次），请在对方「设置 → 系统权限」开启管理员窗口控制"
            )
        } else {
            "对方 Windows 未开启管理员窗口控制，遇到管理员/系统窗口时可能无法点击（请在对方「设置 → 系统权限」开启）"
                .to_owned()
        };
        if let Some((ref dismissed_id, dismissed_count)) = self.peer_uipi_dismissed
            && dismissed_id == device_id
            && uipi_blocked_count > dismissed_count
        {
            self.peer_uipi_dismissed = None;
        }
        self.peer_uipi_warning = Some((device_id.to_owned(), msg, uipi_blocked_count));
    }

    /// Starts a 0-RTT USP live stream to the current target in `self.stream_mode` with
    /// `self.resolution_preset.max_width()` and `self.display_index`.
    pub(crate) fn start_stream(&mut self) -> Option<UiCommand> {
        let target = self.target.clone()?;
        let req_id = self.next_stream_request_id;
        self.next_stream_request_id = self.next_stream_request_id.saturating_add(1);
        self.record_finished_hub_prewarm_request_id();
        self.active_stream_request_id = req_id;
        self.awaiting_hub_prewarm_min_request_id = None;
        self.auto_stream_pending = false;
        self.refresh_rate = LiveRefreshRate::Manual;
        self.pending_action_refresh_at = None;
        self.in_flight = false;
        self.last_error = None;
        self.control_suspended_by_stop = false;
        self.stream_status = UspStreamStatus::Starting;
        // Release any prior ownership token & per-session presentation held by this viewer before
        // clearing `active_stream_session_id` and allocating a fresh token for this stream attempt.
        self.clear_usp_viewer_presentation();
        self.active_stream_session_id = None;
        self.accepted_stream_dims = None;
        self.stream_telemetry = None;
        self.remote_cursor = None;
        self.viewer_presentation_owner =
            Some(unbezel_runtime::allocate_usp_viewer_presentation_owner());
        self.native_gpu_layer_failed = false;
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

    fn record_finished_hub_prewarm_request_id(&mut self) {
        if unbezel_runtime::hub::is_usp_prewarm_request_id(self.active_stream_request_id)
            && self.active_stream_request_id != unbezel_runtime::USP_PREWARM_REQUEST_ID
        {
            self.last_finished_hub_prewarm_request_id = self
                .last_finished_hub_prewarm_request_id
                .max(self.active_stream_request_id);
        }
    }

    /// Attaches this viewer to a known hub-allocated monotonic pre-warm/slide `request_id`,
    /// rotating its presentation ownership token so delayed stops from older attempts cannot clear
    /// this `Starting` attempt or its presentation state.
    pub(crate) fn begin_hub_prewarm_attempt(&mut self, request_id: u64) {
        self.record_finished_hub_prewarm_request_id();
        self.clear_usp_viewer_presentation();
        self.viewer_presentation_owner =
            Some(unbezel_runtime::allocate_usp_viewer_presentation_owner());
        self.active_stream_request_id = request_id;
        self.awaiting_hub_prewarm_min_request_id = None;
        self.active_stream_session_id = None;
        self.accepted_stream_dims = None;
        self.stream_status = UspStreamStatus::Starting;
        self.last_error = None;
        self.control_suspended_by_stop = false;
        self.auto_stream_pending = false;
        self.native_gpu_layer_failed = false;
    }

    /// Enters `Starting` for a hub-initiated pre-warm/slide stream whose monotonic `request_id`
    /// will be allocated `>= min_request_id` (e.g. dormant WAN peer connect), rejecting any
    /// delayed notifications with older pre-warm IDs `< min_request_id`.
    pub(crate) fn begin_pending_hub_prewarm_attempt(&mut self, min_request_id: u64) {
        self.record_finished_hub_prewarm_request_id();
        self.clear_usp_viewer_presentation();
        self.viewer_presentation_owner =
            Some(unbezel_runtime::allocate_usp_viewer_presentation_owner());
        self.active_stream_request_id = 0;
        self.awaiting_hub_prewarm_min_request_id = Some(min_request_id);
        self.active_stream_session_id = None;
        self.accepted_stream_dims = None;
        self.stream_status = UspStreamStatus::Starting;
        self.last_error = None;
        self.control_suspended_by_stop = false;
        self.auto_stream_pending = false;
        self.native_gpu_layer_failed = false;
    }

    pub(crate) fn matches_stream_request_id(&self, request_id: u64) -> bool {
        if let Some(min_id) = self.awaiting_hub_prewarm_min_request_id {
            unbezel_runtime::hub::is_usp_prewarm_request_id(request_id) && request_id >= min_id
        } else {
            request_id == self.active_stream_request_id
        }
    }

    /// Stops any active or starting USP live stream and returns a scoped backend command
    /// (`StopUspStream { session_id: Some(sid) }` when established, or `StopUspStreamForPeer`
    /// when still `Starting` so sibling monitors' concurrent streams are never torn down).
    pub(crate) fn stop_stream(&mut self) -> Option<UiCommand> {
        let target = self.target.clone();
        self.stop_stream_for_target(target.as_ref())
    }

    /// Variant of [`Self::stop_stream`] specifying the outgoing `target` explicitly (used when
    /// a UI dropdown has already mutated `self.target` to the new selection).
    pub(crate) fn stop_stream_for_target(&mut self, target: Option<&UiTarget>) -> Option<UiCommand> {
        self.hide_native_video_layer();
        self.clear_usp_viewer_presentation();
        self.record_finished_hub_prewarm_request_id();
        self.awaiting_hub_prewarm_min_request_id = None;
        let was_active =
            self.stream_status != UspStreamStatus::Idle || self.active_stream_session_id.is_some();
        let sid = self.active_stream_session_id.take();
        self.accepted_stream_dims = None;
        // Advance the active attempt token so in-flight notifications from the stopped attempt
        // can never mutate state or interfere with a subsequent Start attempt.
        self.active_stream_request_id = self.next_stream_request_id;
        self.next_stream_request_id = self.next_stream_request_id.saturating_add(1);
        self.auto_stream_pending = false;
        self.stream_status = UspStreamStatus::Idle;
        self.stream_telemetry = None;
        self.remote_cursor = None;
        self.applied_adaptive_profile_key = None;
        if !was_active {
            return None;
        }
        if let Some(session_id) = sid {
            Some(UiCommand::StopUspStream {
                session_id: Some(session_id),
            })
        } else {
            target
                .cloned()
                .map(|target| UiCommand::StopUspStreamForPeer { target })
        }
    }

    pub(crate) fn select_target(&mut self, target: UiTarget) -> Option<UiCommand> {
        if self.target.as_ref() != Some(&target) {
            let release = self.release_all_control_now();
            self.pending_control_release.extend(release);
            let stop_cmd = self.stop_stream();
            self.display_index = 0;
            self.control_enabled = matches!(target, UiTarget::Peer(_));
            self.control_suspended_by_stop = false;
            self.auto_stream_pending = matches!(target, UiTarget::Peer(_));
            self.ime_open = false;
            self.ime_just_opened = false;
            self.bottom_input_focused = false;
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
            Some(UiTarget::Peer(id)) => {
                snap.connected_peers
                    .iter()
                    .any(|p| (p.connected || p.reachable) && p.device.id.as_str() == id)
                    || ((self.transition_phase.is_in_progress()
                        || self.transition_phase.is_failed())
                        && snap
                            .personal_devices
                            .iter()
                            .any(|d| !d.paused && d.name == *id))
            }
            None => false,
        };
        if !valid && self.target.is_some() {
            let release = self.release_all_control_now();
            self.pending_control_release.extend(release);
            let stop_cmd = self.stop_stream();
            self.target = None;
            self.display_index = 0;
            self.ime_open = false;
            self.ime_just_opened = false;
            self.bottom_input_focused = false;
            self.transition_phase = RemoteTransitionPhase::None;
            self.adaptive_resolution_enabled = false;
            self.applied_adaptive_profile_key = None;
            self.remote_privacy_curtain_active = false;
            self.remote_lock_on_disconnect = false;
            self.clear_frame_state();
            self.type_input.clear();
            self.refresh_rate = LiveRefreshRate::Manual;
            return stop_cmd;
        }
        if let Some(UiTarget::Peer(ref id)) = self.target {
            self.adaptive_resolution_enabled = snap.is_adaptive_resolution_peer(id);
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
        self.control_suspended_by_stop = false;
        Some(UiCommand::CaptureScreen {
            target,
            max_width: max_width.or_else(|| Some(self.refresh_rate.max_width())),
            request_id: req_id,
        })
    }

    pub(crate) fn matches_active_usp_frame(&self, frame: &UspUiFrame) -> bool {
        self.target.as_ref() == Some(&frame.target)
            && self.stream_status != UspStreamStatus::Idle
            && self.matches_stream_request_id(frame.request_id)
            && self
                .active_stream_session_id
                .is_none_or(|sid| sid == frame.session_id)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn on_usp_started(
        &mut self,
        request_id: u64,
        session_id: u64,
        target: &UiTarget,
        mode: UspStreamMode,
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
        mode: UspStreamMode,
    ) {
        if self.target.as_ref() != Some(target)
            || !self.matches_stream_request_id(request_id)
            || self.stream_status == UspStreamStatus::Idle
        {
            return;
        }
        if self.awaiting_hub_prewarm_min_request_id.is_some() {
            self.active_stream_request_id = request_id;
            self.awaiting_hub_prewarm_min_request_id = None;
        }
        self.active_stream_session_id = Some(session_id);
        self.accepted_stream_dims = (width > 0 && height > 0).then_some((width, height));
        self.stream_mode = mode;
        self.stream_status = UspStreamStatus::Streaming;
        if self.transition_phase == RemoteTransitionPhase::ConnectingWorkspace {
            self.transition_phase = RemoteTransitionPhase::None;
        }
        self.last_error = None;
        self.control_suspended_by_stop = false;
    }

    fn drop_frame(&mut self) {
        self.hide_native_video_layer();
        self.last_frame = None;
        self.last_cpu_bitmap = None;
        self.held_frame_since = None;
    }

    /// Drops a picture kept across a path switch if the stream did not resume in time.
    /// Returns how long to wait before checking again.
    pub(crate) fn expire_held_frame(&mut self, now: Instant) -> Option<Duration> {
        let left = HELD_FRAME_TIMEOUT
            .checked_sub(now.saturating_duration_since(self.held_frame_since?))
            .filter(|left| !left.is_zero());
        if left.is_none() {
            self.drop_frame();
        }
        left
    }

    /// Hides the cross-platform native GPU video layer (`CALayer` on macOS / `DirectComposition`
    /// on Windows) and releases any retained GPU surface handle.
    pub(crate) fn hide_native_video_layer(&mut self) {
        if let Some(ref mut layer) = self.native_video_layer {
            layer.hide();
        }
    }

    /// Compatibility alias forwarding callers in sibling modules to [`Self::hide_native_video_layer`].
    pub(crate) fn hide_mac_video_layer(&mut self) {
        self.hide_native_video_layer();
    }

    /// Returns `true` when any `cpui`-drawn stage overlay (header popover/menu, IME capsule,
    /// stage-top drop/error/UIPI banner, or latency HUD) sits over the stage region.
    ///
    /// On Windows, `DirectComposition` composites above the `HWND`'s GDI redirection surface, so
    /// [`Self::wants_native_gpu_layer`] yields to off-UI-thread `CpuScaled` while any of these
    /// overlays are active so controls and notices are never occluded.
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub(crate) fn has_windows_stage_overlay(&self, file_hover: bool) -> bool {
        let has_undismissed_uipi_warning =
            self.peer_uipi_warning
                .as_ref()
                .is_some_and(|(peer_id, _, _)| {
                    self.peer_uipi_dismissed
                        .as_ref()
                        .is_none_or(|(dismissed_id, _)| dismissed_id != peer_id)
                });
        self.popover_open
            || self.hotkeys_open
            || self.ime_open
            || self.drop_feedback.is_some()
            || file_hover
            || self.last_error.is_some()
            || has_undismissed_uipi_warning
            || self.latency_hud_enabled
    }

    /// Returns `true` when the active stage is eligible for zero-copy native GPU presentation
    /// (macOS `CALayer` or Windows `DirectComposition`), independent of whether `last_frame`
    /// already carried a `gpu_surface` so the receiver worker can switch cleanly back from CPU
    /// animation frames to zero-copy GPU.
    pub(crate) fn wants_native_gpu_layer(
        &self,
        ui: &Ui<'_>,
        allow_native_gpu_layer: bool,
        frame_w: u32,
        frame_h: u32,
        stage_w: f32,
        stage_h: f32,
    ) -> bool {
        if !NativeVideoSurfaceHost::is_supported()
            || !allow_native_gpu_layer
            || self.native_gpu_layer_failed
            || is_portrait_frame_on_landscape_host(frame_w, frame_h, stage_w, stage_h)
        {
            return false;
        }
        // On Windows, `cpui` paints popovers/hotkeys/IME/banners/HUD overlays onto the GDI
        // redirection surface beneath the DirectComposition visual tree; yield cleanly to
        // off-UI-thread `CpuScaled` while any stage overlay is active so controls and alerts
        // are never occluded.
        #[cfg(target_os = "windows")]
        if self.has_windows_stage_overlay(ui.input().file_hover) {
            return false;
        }
        let Ok(handle) = ui.window_handle() else {
            return false;
        };
        let raw = handle.as_raw();
        matches!(raw, RawWindowHandle::AppKit(_) | RawWindowHandle::Win32(_))
            && NativeVideoSurfaceHost::supports_raw_window_handle(raw)
    }

    /// Returns `true` when the active frame can be presented via the zero-copy native GPU layer
    /// (macOS `CALayer` or Windows `DirectComposition`).
    pub(crate) fn can_use_native_gpu_layer(
        &self,
        ui: &Ui<'_>,
        allow_native_gpu_layer: bool,
        stage_w: f32,
        stage_h: f32,
    ) -> bool {
        let Some(ref frame) = self.last_frame else {
            return false;
        };
        frame.gpu_surface.is_some()
            && self.wants_native_gpu_layer(
                ui,
                allow_native_gpu_layer,
                frame.width,
                frame.height,
                stage_w,
                stage_h,
            )
    }

    fn sync_native_video_layer(
        &mut self,
        ui: &Ui<'_>,
        stage_rect: Rect,
        video_rect: Rect,
        surface: &dyn FrameSurface,
    ) -> bool {
        if !NativeVideoSurfaceHost::is_supported() {
            self.hide_native_video_layer();
            return false;
        }
        let Ok(window_handle) = ui.window_handle() else {
            self.hide_native_video_layer();
            return false;
        };
        if !NativeVideoSurfaceHost::supports_window_handle(window_handle) {
            self.hide_native_video_layer();
            return false;
        }
        if self.native_video_layer.is_none() {
            match NativeVideoSurfaceHost::new() {
                Ok(host) => self.native_video_layer = Some(host),
                Err(_) => return false,
            }
        }
        let Some(ref mut host) = self.native_video_layer else {
            return false;
        };
        let ok = host
            .sync_surface(
                window_handle,
                (
                    f64::from(stage_rect.x),
                    f64::from(stage_rect.y),
                    f64::from(stage_rect.w.max(1.0)),
                    f64::from(stage_rect.h.max(1.0)),
                ),
                (
                    f64::from(video_rect.x),
                    f64::from(video_rect.y),
                    f64::from(video_rect.w.max(1.0)),
                    f64::from(video_rect.h.max(1.0)),
                ),
                f64::from(ui.scale_factor()),
                surface,
                STAGE_BACKDROP_HEX,
            )
            .is_ok();
        if !ok {
            host.hide();
        }
        ok
    }

    pub(crate) fn on_usp_frame(&mut self, frame: UspUiFrame) {
        if !self.matches_active_usp_frame(&frame) {
            return;
        }
        if frame.width == 0 || frame.height == 0 {
            return;
        }
        let expected_src_len = (frame.width as usize)
            .saturating_mul(frame.height as usize)
            .saturating_mul(4);
        let (bmp_w, bmp_h) = frame.bitmap_dimensions();
        let now = Instant::now();
        let decoded = if let Some(gpu_surface) = frame.gpu_surface {
            DecodedRemoteFrame::from_gpu_surface(
                frame.target,
                gpu_surface,
                frame.width,
                frame.height,
                frame.logical_width.max(1),
                frame.logical_height.max(1),
                frame.display_index,
                frame.logical_origin_x,
                frame.logical_origin_y,
                expected_src_len,
                now,
            )
        } else {
            if bmp_w == 0 || bmp_h == 0 {
                return;
            }
            let expected_bmp_len = (bmp_w as usize)
                .saturating_mul(bmp_h as usize)
                .saturating_mul(4);
            if frame.rgba.len() != expected_bmp_len {
                return;
            }
            let bytes_len = frame.rgba.len();
            // Zero-copy handoff: `frame.rgba` is already opaque RGBA8 in `Arc<[u8]>` sized to
            // `(bmp_w, bmp_h)` (matching the viewer's physical draw size 1:1 when pre-scaled off
            // the UI thread), while `DecodedRemoteFrame::{width,height}` preserves the true remote
            // source resolution for aspect fitting, telemetry HUD, and hardware cursor mapping.
            let Some(bitmap) = Bitmap::from_rgba(bmp_w, bmp_h, frame.rgba) else {
                self.last_error = Some("构建 USP 实时画面位图失败".to_owned());
                return;
            };
            self.last_cpu_bitmap = Some(bitmap.clone());
            DecodedRemoteFrame::from_bitmap(
                frame.target,
                bitmap,
                frame.width,
                frame.height,
                frame.logical_width.max(1),
                frame.logical_height.max(1),
                frame.display_index,
                frame.logical_origin_x,
                frame.logical_origin_y,
                bytes_len,
                now,
            )
        };
        if self.awaiting_hub_prewarm_min_request_id.is_some() {
            self.active_stream_request_id = frame.request_id;
            self.awaiting_hub_prewarm_min_request_id = None;
        }
        self.active_stream_session_id = Some(frame.session_id);
        self.stream_status = UspStreamStatus::Streaming;
        self.transition_phase = RemoteTransitionPhase::None;
        self.in_flight = false;
        self.last_error = None;
        self.measured_fps = frame.telemetry.fps;
        self.stream_telemetry = Some(frame.telemetry);
        self.last_frame = Some(decoded);
        self.held_frame_since = None;
    }

    pub(crate) fn on_usp_cursor(&mut self, cur: UspUiCursor) {
        if self.target.as_ref() != Some(&cur.target)
            || self.stream_status == UspStreamStatus::Idle
            || !self.matches_stream_request_id(cur.request_id)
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
            || !self.matches_stream_request_id(request_id)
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

    /// Applies a USP stream stop event when it matches this viewer's current target, request ID,
    /// and session ID. Returns `true` iff the stop was accepted for this viewer's active attempt.
    pub(crate) fn on_usp_stopped(
        &mut self,
        request_id: u64,
        session_id: Option<u64>,
        target: &UiTarget,
        reason: Option<String>,
        is_error: bool,
    ) -> bool {
        if self.target.as_ref() != Some(target) {
            return false;
        }
        if request_id > 0 && !self.matches_stream_request_id(request_id) {
            return false;
        }
        if request_id == 0 && session_id.is_some() && self.active_stream_session_id.is_none() {
            return false;
        }
        if let (Some(active), Some(stopped)) = (self.active_stream_session_id, session_id)
            && active != stopped
        {
            return false;
        }
        if unbezel_runtime::hub::is_usp_prewarm_request_id(request_id)
            && request_id != unbezel_runtime::USP_PREWARM_REQUEST_ID
        {
            self.last_finished_hub_prewarm_request_id =
                self.last_finished_hub_prewarm_request_id.max(request_id);
        }
        self.record_finished_hub_prewarm_request_id();
        self.awaiting_hub_prewarm_min_request_id = None;
        let orientation_changed = reason
            .as_deref()
            .is_some_and(|r| r.contains("orientation_changed"));
        // Re-offer only from a still-open, matching viewer. A fresh session rechecks
        // permissions and cannot replay the previous generation's pressed keys.
        let upgrading = is_error
            && self.is_usp_active()
            && reason.as_deref() == Some(unbezel_runtime::hub::USP_PATH_UPGRADED);
        self.auto_stream_pending = orientation_changed || upgrading;
        self.clear_usp_viewer_presentation();
        self.stream_status = UspStreamStatus::Idle;
        self.active_stream_session_id = None;
        self.accepted_stream_dims = None;
        self.stream_telemetry = None;
        self.remote_cursor = None;
        if orientation_changed {
            self.last_error = None;
        } else {
            // Drop frozen frames immediately so a host-side disconnect or stream tear-down never
            // leaves stale remote visuals on screen or keeps forwarding hover/keyboard input.
            // A path switch resumes within moments: keep the picture, but not for long.
            if upgrading && self.last_frame.is_some() {
                self.held_frame_since.get_or_insert_with(Instant::now);
            } else {
                self.drop_frame();
            }
            self.hover_coords = None;
            self.hover_local_pos = None;
            self.last_click_feedback = None;
            self.measured_fps = 0.0;
            self.control_suspended_by_stop = true;
            let release = self.release_all_control_now();
            self.pending_control_release.extend(release);
            if upgrading {
                self.last_error = None;
                if self.transition_phase == RemoteTransitionPhase::ConnectingWorkspace {
                    self.transition_phase = RemoteTransitionPhase::None;
                }
            } else if is_error && let Some(err) = reason {
                if self.transition_phase == RemoteTransitionPhase::ConnectingWorkspace {
                    self.transition_phase = RemoteTransitionPhase::None;
                }
                self.last_error = Some(err);
            }
        }
        true
    }

    /// Tears down frozen visuals and active remote input when the controlled host explicitly
    /// revokes control (e.g. clicking「断开控制」or pressing `Esc×3`), covering both active USP
    /// streams and single-frame / idle viewer windows.
    pub(crate) fn on_host_disconnected_control(
        &mut self,
        target: &UiTarget,
        reason: String,
    ) -> Option<UiCommand> {
        if self.target.as_ref() != Some(target) {
            return None;
        }
        let stop_cmd = self.stop_stream();
        let release = self.release_all_control_now();
        self.pending_control_release.extend(release);
        self.drop_frame();
        self.clear_usp_viewer_presentation();
        self.hover_coords = None;
        self.hover_local_pos = None;
        self.last_click_feedback = None;
        self.remote_cursor = None;
        self.measured_fps = 0.0;
        self.in_flight = false;
        self.auto_stream_pending = false;
        self.control_suspended_by_stop = true;
        self.transition_phase = RemoteTransitionPhase::None;
        self.last_error = Some(reason);
        stop_cmd
    }

    pub(crate) fn on_frame(&mut self, frame: ScreenshotFrame) {
        if self.target.as_ref() != Some(&frame.target) || frame.request_id != self.active_request_id
        {
            return;
        }
        self.in_flight = false;
        self.last_error = None;
        self.control_suspended_by_stop = false;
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
                self.held_frame_since = None;
                self.last_cpu_bitmap = Some(bitmap.clone());
                self.last_frame = Some(DecodedRemoteFrame::from_bitmap(
                    frame.target,
                    bitmap,
                    frame.width,
                    frame.height,
                    frame.logical_width.max(1),
                    frame.logical_height.max(1),
                    0,
                    0.0,
                    0.0,
                    frame.png_bytes.len(),
                    now,
                ));
            }
            Err(e) => {
                self.last_error = Some(format!("解码画面帧失败: {e}"));
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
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

pub(crate) fn target_monitors_for<'a>(
    snap: &'a AppSnapshot,
    target: Option<&UiTarget>,
) -> &'a [MonitorRect] {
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

pub(crate) fn target_platform_for(snap: &AppSnapshot, target: Option<&UiTarget>) -> Platform {
    match target {
        Some(UiTarget::Peer(id)) => snap
            .connected_peers
            .iter()
            .find(|p| p.connected && p.device.id.as_str() == id)
            .map_or(Platform::Windows, |p| p.device.platform),
        _ => Platform::MacOs,
    }
}

pub(crate) fn build_display_options(monitors: &[MonitorRect]) -> Vec<(u32, String)> {
    monitors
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
        .collect()
}

/// Device selector options for the remote viewer header: lists only connected remote peers
/// without exposing local debug entries to normal users.
pub(crate) fn build_viewer_target_options(
    snap: &AppSnapshot,
    current: Option<&UiTarget>,
) -> Vec<(Option<UiTarget>, String)> {
    let mut out = Vec::with_capacity(snap.connected_peers.len() + 2);
    for peer in snap
        .connected_peers
        .iter()
        .filter(|p| p.connected || p.reachable)
    {
        let id = peer.device.id.as_str().to_owned();
        let label = if peer.device.name.trim().is_empty() {
            id.clone()
        } else {
            peer.device.name.clone()
        };
        out.push((Some(UiTarget::Peer(id)), label));
    }
    if current == Some(&UiTarget::Local) {
        out.push((Some(UiTarget::Local), snap.local_id().to_owned()));
    }
    if current.is_none() || out.is_empty() {
        out.insert(0, (None, "选择设备".into()));
    }
    out
}

/// Shared target options used by clipboard device switcher in `main.rs`.
pub(crate) fn build_target_options(snap: &AppSnapshot) -> Vec<(Option<UiTarget>, String)> {
    let mut out = Vec::with_capacity(1 + snap.connected_peers.len());
    for peer in snap.connected_peers.iter().filter(|p| p.connected) {
        let id = peer.device.id.as_str().to_owned();
        out.push((Some(UiTarget::Peer(id.clone())), format!("{id}（已连接）")));
    }
    let local = snap.local_id().to_owned();
    out.push((Some(UiTarget::Local), format!("{local}（本机）")));
    out
}

/// Handles files dragged and dropped onto a remote screen window or slide viewport.
/// Returns `true` when external files are actively hovering over the viewport for a valid peer.
pub(crate) fn handle_remote_file_drop(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    viewer: &mut RemoteViewerState,
    now: Instant,
    commands: &mut Vec<UiCommand>,
) -> bool {
    let dragging = ui.input().file_hover || !ui.dropped_files().is_empty();
    let current = match &viewer.target {
        Some(UiTarget::Peer(id)) if dragging => snap.file_recipient(id).and_then(|recipient| {
            let p = snap.peer_by_id(id)?;
            let native = viewer.is_live_control_active() && p.native_file_drag;
            Some((recipient, p.generation, native))
        }),
        _ => None,
    };
    if !dragging {
        viewer.drop_peer = None;
    } else if viewer.drop_peer.is_none() {
        viewer.drop_peer.clone_from(&current);
    }
    let eligible = current.is_some() && viewer.drop_peer == current;
    if !ui.dropped_files().is_empty() {
        if !eligible {
            viewer.drop_peer = None;
            viewer.drop_feedback = Some(("设备连接或控制模式已变化，拖放已取消".into(), now));
        } else if let Some((recipient, _, false)) = current {
            let label = UiTarget::Peer(recipient.id.clone())
                .display_label(snap.local_id())
                .to_owned();
            let paths = ui
                .dropped_files()
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            commands.push(UiCommand::SendFiles { recipient, paths });
            viewer.drop_feedback = Some((format!("正在发送到 {label} 的收件箱"), now));
            viewer.drop_peer = None;
        } else {
            // The frame hit test below replaces this feedback only for an
            // actual canvas drop. Never redirect a missed drop to the inbox.
            viewer.drop_feedback = Some(("拖放已取消，请拖到实时画面内".into(), now));
        }
    }
    if let Some((_, at)) = viewer.drop_feedback {
        if now.saturating_duration_since(at) > Duration::from_millis(2500) {
            viewer.drop_feedback = None;
        } else {
            ui.request_repaint_after(Duration::from_millis(250));
        }
    }
    ui.input().file_hover && eligible
}

pub(crate) fn is_host_revoked_error(reason: &str) -> bool {
    reason.contains("stopped_by_host")
        || reason.contains("对方已主动断开远程控制")
        || reason.contains("对方已断开远程控制")
        || reason.contains("permission_revoked")
        || reason.contains("对端已关闭远端查看权限")
        || reason.contains("user_denied")
        || reason.contains("对端未开启远端查看权限")
}

/// Shared segmented `控制 / 仅看` mode toggle capsule matching Unbezel's light design baseline.
pub(crate) fn render_control_mode_segmented(
    ui: &mut Ui<'_>,
    viewer: &mut RemoteViewerState,
    commands: &mut Vec<UiCommand>,
) {
    let theme = ui.theme();
    let remote = viewer.is_remote_target();
    let live = viewer.control_enabled && remote;
    let seg_theme = Theme {
        radius: 8.0,
        ..theme
    };
    ui.row()
        .p(2)
        .gap(2)
        .rounded(10)
        .bg(theme.muted)
        .border(1, theme.border)
        .items_center()
        .children(|ui| {
            ui.with_theme(seg_theme, |ui| {
                let ctrl = ui
                    .button("可控制")
                    .small()
                    .disabled(!remote)
                    .tooltip("开启实时鼠标与键盘控制");
                let ctrl = if live { ctrl.primary() } else { ctrl.ghost() };
                if ctrl.clicked() && !viewer.control_enabled {
                    viewer.control_enabled = true;
                }

                let view = ui
                    .button("仅查看")
                    .small()
                    .tooltip("仅观看远端画面，不发送键鼠事件");
                let view = if live { view.ghost() } else { view.primary() };
                if view.clicked() && viewer.control_enabled {
                    viewer.control_enabled = false;
                    commands.extend(viewer.release_all_control_now());
                }
            });
        });
}

/// Shared zero-restart 5ms remote audio mute/unmute icon button.
pub(crate) fn render_audio_toggle_button(
    ui: &mut Ui<'_>,
    viewer: &mut RemoteViewerState,
    commands: &mut Vec<UiCommand>,
) {
    if !viewer.is_remote_target() {
        return;
    }
    let muted = viewer.audio_muted;
    let label = if muted { "静音" } else { "声音" };
    let icon = if muted {
        IconName::VolumeOff
    } else {
        IconName::VolumeHigh
    };
    let btn = ui
        .button(label)
        .icon(icon)
        .icon_only()
        .small()
        .tooltip(if muted {
            "远端声音已静音（点击即时开启）"
        } else {
            "远端声音已开启（点击即时静音）"
        });
    let btn = if muted { btn.ghost() } else { btn.outline() };
    if btn.clicked() {
        viewer.audio_muted = !viewer.audio_muted;
        viewer.user_muted_override = viewer.audio_muted;
        if let Some(session_id) = viewer.active_stream_session_id {
            commands.push(UiCommand::SetUspAudioMuted {
                session_id: Some(session_id),
                muted: viewer.audio_muted,
            });
        }
    }
}

/// Shared on-demand floating IME text input icon toggle button.
pub(crate) fn render_ime_toggle_button(ui: &mut Ui<'_>, viewer: &mut RemoteViewerState) {
    let active = viewer.ime_open;
    let btn = ui
        .button("文本输入")
        .icon(IconName::Font)
        .icon_only()
        .small()
        .disabled(viewer.target.is_none())
        .tooltip(if active {
            "关闭底部中文/文本输入框 (Esc)"
        } else {
            "打开本地输入法文本输入框"
        });
    let btn = if active { btn.primary() } else { btn.ghost() };
    if btn.clicked() {
        viewer.toggle_ime();
    }
}

/// Shared compact Android/Phone bottom navigation bar (`返回 / 主页 / 最近任务 / 通知栏 / 亮屏 /
/// 锁屏 / 文本输入`) wired to `UiCommand::RemoteUiAction` (`AgentUiAction::GlobalAction`) and
/// reused by both the edge-docked Phone Drawer (`slide_viewport.rs`) and standalone Phone Window.
pub(crate) fn render_phone_nav_bar(
    ui: &mut Ui<'_>,
    viewer: &mut RemoteViewerState,
    commands: &mut Vec<UiCommand>,
) {
    let theme = ui.theme();
    let pill_theme = Theme {
        radius: 9.0,
        ..theme
    };
    let live = viewer.is_live_control_active();
    let actions: [(IconName, &str, &str, DeviceGlobalAction); 6] = [
        (IconName::ChevronLeft, "返回", "返回上一页（也可在画面右键）", DeviceGlobalAction::Back),
        (IconName::Smartphone, "主页", "回到手机桌面", DeviceGlobalAction::Home),
        (IconName::Layers, "最近任务", "打开最近任务切换器", DeviceGlobalAction::Recents),
        (IconName::Inbox, "通知栏", "展开手机通知栏", DeviceGlobalAction::Notifications),
        (IconName::Sparkle, "亮屏", "唤醒手机屏幕（增强模式）", DeviceGlobalAction::WakeScreen),
        (IconName::Lock, "锁屏", "锁定手机屏幕（增强模式）", DeviceGlobalAction::LockScreen),
    ];

    ui.row()
        .w_fill()
        .h(PHONE_NAV_BAR_HEIGHT)
        .px(10)
        .gap(4)
        .bg(theme.surface)
        .items_center()
        .justify_between()
        .children(|ui| {
            ui.with_theme(pill_theme, |ui| {
                for (icon, label, tip, global_action) in actions {
                    if ui
                        .button(label)
                        .icon(icon)
                        .icon_only()
                        .ghost()
                        .small()
                        .disabled(!live)
                        .tooltip(tip)
                        .clicked()
                        && let Some(target) = viewer.target.clone()
                    {
                        commands.push(UiCommand::RemoteUiAction {
                            target,
                            action: AgentUiAction::GlobalAction {
                                action: global_action,
                            },
                            label: label.to_owned(),
                        });
                        viewer.schedule_post_action_refresh();
                    }
                }
                render_ime_toggle_button(ui, viewer);
            });
        });
}

/// Shared platform-adaptive hotkeys dropdown menu (includes relative pointer lock,
/// Windows `Ctrl+Alt+Del` SAS injection, and emergency key release).
/// Returns `true` while the dropdown menu is open.
#[allow(clippy::too_many_lines)]
pub(crate) fn render_hotkeys_menu_button(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    viewer: &mut RemoteViewerState,
    compact: bool,
    commands: &mut Vec<UiCommand>,
) -> bool {
    let target_platform = target_platform_for(snap, viewer.target.as_ref());
    let live = viewer.is_live_control_active();
    let locked = viewer.relative_pointer_lock;
    let tip = if locked {
        "相对指针已锁定（点击打开快捷键或解除锁定，双击 Esc 也可退出）"
    } else {
        "快捷键与相对指针锁定"
    };
    let btn = ui
        .button("快捷键")
        .icon(IconName::Keyboard)
        .small()
        .disabled(!live)
        .tooltip(tip);
    let btn = if compact { btn.icon_only() } else { btn };
    let btn = if locked { btn.primary() } else { btn.ghost() };
    let trigger = btn.response();

    let open = ui
        .dropdown_menu(&trigger)
        .children(|ui| {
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
                        modifiers: vec![KeyCode::ControlLeft, KeyCode::AltLeft],
                        key: KeyCode::Delete,
                    });
                }

                ui.separator();

                let rel_label = if viewer.relative_pointer_lock {
                    "退出相对指针锁定"
                } else {
                    "相对指针锁定（3D / 游戏）"
                };
                if ui
                    .menu_item(rel_label)
                    .icon(if viewer.relative_pointer_lock {
                        IconName::Unlock
                    } else {
                        IconName::Lock
                    })
                    .clicked()
                {
                    let next = !viewer.relative_pointer_lock;
                    viewer.relative_pointer_lock = next;
                    commands.push(UiCommand::SetRemoteWindowRelativeLock {
                        target: if next { viewer.target.clone() } else { None },
                        locked: next,
                    });
                }

                if let UiTarget::Peer(ref peer_id) = target {
                    ui.separator();
                    let curtain_label = if viewer.remote_privacy_curtain_active {
                        "关闭远端隐私黑屏"
                    } else {
                        "远控时开启隐私黑屏"
                    };
                    if ui.menu_item(curtain_label).clicked() {
                        let next_mask = !viewer.remote_privacy_curtain_active;
                        viewer.remote_privacy_curtain_active = next_mask;
                        commands.push(UiCommand::SetRemotePrivacyCurtain {
                            device_id: peer_id.clone(),
                            config: PrivacyCurtainConfig {
                                mask_display: next_mask,
                                lock_on_disconnect: viewer.remote_lock_on_disconnect,
                            },
                        });
                    }
                    let lock_label = if viewer.remote_lock_on_disconnect {
                        "取消断开远控后自动锁屏"
                    } else {
                        "断开远控后自动锁屏"
                    };
                    if ui.menu_item(lock_label).clicked() {
                        let next_lock = !viewer.remote_lock_on_disconnect;
                        viewer.remote_lock_on_disconnect = next_lock;
                        commands.push(UiCommand::SetRemotePrivacyCurtain {
                            device_id: peer_id.clone(),
                            config: PrivacyCurtainConfig {
                                mask_display: viewer.remote_privacy_curtain_active,
                                lock_on_disconnect: next_lock,
                            },
                        });
                    }
                }

                ui.separator();

                if ui.menu_item("释放全部按键 (Esc × 2)").clicked() {
                    commands.extend(viewer.release_all_control_now());
                    commands.push(UiCommand::EmergencyEscape);
                }
            }
        })
        .is_some();
    viewer.hotkeys_open = open;
    open
}

/// Shared compact telemetry pill button + rich quality/mode/resolution/diagnostics popover.
/// Returns `true` while the popover is open.
#[allow(clippy::too_many_lines)]
pub(crate) fn render_telemetry_quality_popover(
    ui: &mut Ui<'_>,
    viewer: &mut RemoteViewerState,
    commands: &mut Vec<UiCommand>,
) -> bool {
    let (pill_label, pill_tip, icon) = match viewer.stream_status {
        UspStreamStatus::Starting => (
            "连接中…".to_owned(),
            "正在建立 0-RTT USP 加密实时串流，点击调整画质与模式".to_owned(),
            IconName::Wifi,
        ),
        UspStreamStatus::Streaming => {
            if let Some(ref tel) = viewer.stream_telemetry {
                (
                    format_usp_telemetry_compact(tel),
                    format_usp_telemetry_detail(tel),
                    IconName::Wifi,
                )
            } else {
                (
                    "实时串流".to_owned(),
                    "点击调整串流模式、分辨率上限或查看诊断信息".to_owned(),
                    IconName::Wifi,
                )
            }
        }
        UspStreamStatus::Idle => (
            "画质".to_owned(),
            "调整串流模式、分辨率上限或刷新单帧画面".to_owned(),
            IconName::Settings,
        ),
    };

    let trigger = ui
        .button(&pill_label)
        .icon(icon)
        .outline()
        .small()
        .tooltip(&pill_tip)
        .response();

    let open = ui
        .popover(&trigger)
        .side(Side::Bottom)
        .align(Align::End)
        .w(300)
        .children(|ui| {
            let theme = ui.theme();
            let chip_theme = Theme {
                radius: 8.0,
                ..theme
            };
            ui.column().w_fill().gap(10).children(|ui| {
                // Stream mode selector
                ui.column().w_fill().gap(6).children(|ui| {
                    ui.text("画面模式").text_sm().font_semibold();
                    ui.with_theme(chip_theme, |ui| {
                        ui.row().w_fill().gap(6).children(|ui| {
                            for (mode, label) in [
                                (UspStreamMode::HybridAdaptive, "混合自适应"),
                                (UspStreamMode::UltraLowLatencyVideo, "极速视频"),
                                (UspStreamMode::SharpDesktop, "锐利办公"),
                            ] {
                                let selected = viewer.stream_mode == mode;
                                let btn = ui.button(label).small().w(Sizing::FILL);
                                let btn = if selected {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                };
                                if btn.clicked() && viewer.stream_mode != mode {
                                    viewer.stream_mode = mode;
                                    if viewer.is_usp_active()
                                        && let Some(cmd) = viewer.start_stream()
                                    {
                                        commands.push(cmd);
                                    }
                                }
                            }
                        });
                    });
                });

                // Resolution cap selector
                ui.column().w_fill().gap(6).children(|ui| {
                    ui.text("分辨率上限").text_sm().font_semibold();
                    ui.with_theme(chip_theme, |ui| {
                        ui.row().w_fill().gap(6).children(|ui| {
                            for preset in [
                                StreamResolutionPreset::Native4K,
                                StreamResolutionPreset::Qhd2560,
                                StreamResolutionPreset::Standard1600,
                            ] {
                                let selected = viewer.resolution_preset == preset;
                                let btn = ui.button(preset.label()).small().w(Sizing::FILL);
                                let btn = if selected {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                };
                                if btn.clicked() && viewer.resolution_preset != preset {
                                    viewer.resolution_preset = preset;
                                    if viewer.is_usp_active()
                                        && let Some(cmd) = viewer.start_stream()
                                    {
                                        commands.push(cmd);
                                    }
                                }
                            }
                        });
                    });
                });

                // Adaptive resolution / DPI matching toggle (default OFF, per-device memory)
                if let Some(UiTarget::Peer(peer_id)) = viewer.target.clone() {
                    let mut adapt = viewer.adaptive_resolution_enabled;
                    ui.row()
                        .w_fill()
                        .items_center()
                        .justify_between()
                        .gap(8)
                        .children(|ui| {
                            ui.column().w(Sizing::FILL).gap(1).children(|ui| {
                                ui.text("适配本屏尺寸").text_sm().font_semibold();
                                ui.text("临时匹配当前窗口宽高比，断开后自动还原")
                                    .text_size(11.0)
                                    .muted();
                            });
                            if ui.switch(&mut adapt, "").changed() {
                                viewer.adaptive_resolution_enabled = adapt;
                                commands.push(UiCommand::SetAdaptiveResolutionPref {
                                    device_id: peer_id.clone(),
                                    enabled: adapt,
                                });
                                let (vw, vh) = ui.window_size();
                                let scale = resolve_window_monitor_scale(ui, None);
                                let (req_w, req_h, req_scale) =
                                    resolve_adaptive_profile_logical_request(vw, vh, scale);
                                viewer.applied_adaptive_profile_key = if adapt {
                                    viewer
                                        .active_stream_session_id
                                        .map(|sid| (peer_id.clone(), viewer.display_index, sid))
                                } else {
                                    None
                                };
                                commands.push(UiCommand::SetRemoteDisplayProfile {
                                    device_id: peer_id,
                                    display_index: viewer.display_index,
                                    width: if adapt { req_w } else { 0 },
                                    height: if adapt { req_h } else { 0 },
                                    scale_factor: if adapt { req_scale } else { 1.0 },
                                    restore: !adapt,
                                });
                            }
                        });
                }

                // Live diagnostics block (FEC, transport, bitrate, GPU CAS, audio, frame meta)
                ui.separator();
                ui.column().w_fill().gap(4).children(|ui| {
                    ui.row().w_fill().items_center().justify_between().children(|ui| {
                        ui.text("实时诊断").text_sm().font_semibold();
                        if viewer.kb_passthrough_active {
                            ui.badge("键盘直通").primary();
                        }
                    });
                    if let Some(ref tel) = viewer.stream_telemetry {
                        let primary_line = format!(
                            "{} ({}) · {:.1} fps · {} · RTT {}",
                            tel.mode_label,
                            tel.transport_label(),
                            tel.fps.max(0.0),
                            format_bitrate_kbps(tel.bitrate_kbps),
                            format_rtt_us(tel.rtt_us),
                        );
                        ui.text(primary_line).text_sm().mono().truncate();

                        let secondary_line = format_usp_telemetry_secondary(tel, true);
                        ui.text(secondary_line).text_sm().mono().muted().truncate();

                        let peer_total_bytes = match viewer.target.as_ref() {
                            Some(UiTarget::Peer(peer_id)) => viewer
                                .traffic_summary
                                .usp
                                .peers
                                .iter()
                                .find(|p| p.peer_id == *peer_id)
                                .map(|p| p.totals.total_bytes()),
                            _ => None,
                        };
                        if let Some(traffic_line) =
                            format_usp_session_traffic_line(tel, peer_total_bytes)
                        {
                            ui.text(&traffic_line)
                                .text_sm()
                                .mono()
                                .muted()
                                .truncate()
                                .tooltip(&traffic_line);
                        }

                        let mut stage_parts = Vec::with_capacity(5);
                        if !tel.codec_label.is_empty() {
                            stage_parts.push(tel.codec_label.clone());
                        }
                        if tel.decode_us > 0 {
                            stage_parts.push(format!("解码 {}", format_prep_us(tel.decode_us)));
                        }
                        if tel.frame_interval_us > 0 {
                            stage_parts
                                .push(format!("帧间隔 {}", format_prep_us(tel.frame_interval_us)));
                        }
                        if tel.rtt_p99_us > 0 {
                            stage_parts.push(format!("p99 {}", format_rtt_us(tel.rtt_p99_us)));
                        }
                        if tel.frames_dropped > 0 {
                            stage_parts.push(format!("掉帧 {}", tel.frames_dropped));
                        }
                        if !stage_parts.is_empty() {
                            ui.text(stage_parts.join(" · "))
                                .text_sm()
                                .mono()
                                .muted()
                                .truncate();
                        }

                        if tel.startup_first_frame_ms > 0
                            || tel.startup_offer_to_accept_ms > 0
                            || viewer.last_slide_startup_ms.is_some()
                        {
                            let mut start_parts = Vec::with_capacity(3);
                            if tel.startup_first_frame_ms > 0 || tel.startup_offer_to_accept_ms > 0
                            {
                                start_parts.push(format!(
                                    "建流 {}ms (协商 {}ms)",
                                    tel.startup_first_frame_ms, tel.startup_offer_to_accept_ms
                                ));
                            }
                            if let Some((edge_ms, enter_ms, warm)) = viewer.last_slide_startup_ms {
                                if warm {
                                    start_parts
                                        .push(format!("滑屏 边缘 {edge_ms}ms · 首帧 0ms(预热)"));
                                } else {
                                    start_parts
                                        .push(format!("滑屏 边缘 {edge_ms}ms · 首帧 {enter_ms}ms"));
                                }
                            }
                            ui.text(start_parts.join(" · "))
                                .text_sm()
                                .mono()
                                .muted()
                                .truncate();
                        }

                        let mut hw_parts = Vec::new();
                        if tel.gpu_zero_copy && tel.gpu_cas_active {
                            hw_parts.push(gpu_cas_label().to_owned());
                        } else if tel.gpu_zero_copy {
                            hw_parts.push("GPU 零拷贝".to_owned());
                        }
                        if tel.audio_active {
                            hw_parts.push(format!(
                                "音频 {} 帧 (PLC {})",
                                tel.audio_frames_rx, tel.audio_plc_frames
                            ));
                        }
                        if !hw_parts.is_empty() {
                            ui.text(hw_parts.join(" · "))
                                .text_sm()
                                .mono()
                                .muted()
                                .truncate();
                        }
                    } else {
                        ui.text("尚未收到实时串流遥测").text_sm().muted();
                    }

                    if let Some(ref frame) = viewer.last_frame {
                        let hidpi = (frame.width as f32) / (frame.logical_width.max(1) as f32);
                        let prefix = if frame.display_index > 0 {
                            format!("屏{} · ", frame.display_index + 1)
                        } else {
                            String::new()
                        };
                        let meta = if viewer.is_usp_active() {
                            if hidpi >= 1.45 {
                                format!("{prefix}{}×{} · {:.1}×", frame.width, frame.height, hidpi)
                            } else {
                                format!("{prefix}{}×{}", frame.width, frame.height)
                            }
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

                // Quick diagnostics actions: latency HUD, manual stutter mark, 15s high-density trace, bundle export
                ui.separator();
                ui.with_theme(chip_theme, |ui| {
                    ui.column().w_fill().gap(6).children(|ui| {
                        ui.row().w_fill().gap(6).children(|ui| {
                            let hud_btn = ui
                                .button(if viewer.latency_hud_enabled {
                                    "隐藏延迟条"
                                } else {
                                    "延迟条"
                                })
                                .small()
                                .w(Sizing::FILL)
                                .tooltip("在画面左下角显示实时分阶段延迟 HUD");
                            let hud_btn = if viewer.latency_hud_enabled {
                                hud_btn.primary()
                            } else {
                                hud_btn.outline()
                            };
                            if hud_btn.clicked() {
                                viewer.latency_hud_enabled = !viewer.latency_hud_enabled;
                            }
                            let mark_label = if viewer.trace_status.anomaly_count > 0 {
                                format!("标记卡顿 ({})", viewer.trace_status.anomaly_count)
                            } else {
                                "标记卡顿".to_owned()
                            };
                            let mark_btn = ui
                                .button(&mark_label)
                                .small()
                                .w(Sizing::FILL)
                                .tooltip(
                                    "立即锁定此刻前 20 秒 + 后 5 秒的卡顿现场，导出诊断包时自动附带",
                                );
                            let mark_btn = if viewer.trace_status.freeze_pending {
                                mark_btn.primary()
                            } else {
                                mark_btn.outline()
                            };
                            if mark_btn.clicked() {
                                commands.push(UiCommand::MarkLatencyAnomaly { reason: None });
                            }
                        });
                        ui.row().w_fill().gap(6).children(|ui| {
                            let tracing_now = trace_is_active(&viewer.trace_status);
                            let trace_label = if tracing_now {
                                let rem = trace_remaining_secs(&viewer.trace_status);
                                if rem > 0 {
                                    format!("停止追踪 ({rem}s)")
                                } else {
                                    "停止追踪".to_owned()
                                }
                            } else {
                                "录 15s 追踪".to_owned()
                            };
                            let trace_btn = ui
                                .button(&trace_label)
                                .small()
                                .w(Sizing::FILL)
                                .tooltip(if tracing_now {
                                    "立即停止高频延迟追踪，保留已采集样本"
                                } else {
                                    "高频全量记录未来 15 秒的逐帧与指针延迟样本"
                                });
                            let trace_btn = if tracing_now {
                                trace_btn.primary()
                            } else {
                                trace_btn.outline()
                            };
                            if trace_btn.clicked() {
                                if tracing_now {
                                    commands.push(UiCommand::StopLatencyTrace);
                                } else {
                                    commands.push(UiCommand::StartLatencyTrace { duration_secs: 15 });
                                }
                            }
                            if ui
                                .button("导出诊断包")
                                .outline()
                                .small()
                                .w(Sizing::FILL)
                                .tooltip("打包本机与当前对端的网络自检、USP 指标、黑匣子追踪与卡顿现场 (.zip)")
                                .clicked()
                            {
                                let target_peer = match viewer.target {
                                    Some(UiTarget::Peer(ref id)) => Some(id.clone()),
                                    _ => None,
                                };
                                commands.push(UiCommand::ExportDiagnosticBundle { target_peer });
                            }
                        });
                        if viewer.trace_status.always_on
                            || viewer.trace_status.anomaly_count > 0
                            || viewer.trace_status.freeze_pending
                        {
                            let caption = if viewer.trace_status.freeze_pending {
                                format!(
                                    "黑匣子正锁定卡顿现场（续录后 5 秒，共 {} 份）",
                                    viewer.trace_status.anomaly_count
                                )
                            } else if viewer.trace_status.anomaly_count > 0 {
                                format!(
                                    "黑匣子常驻 · 已锁定 {} 份卡顿现场（导出时自动附带）",
                                    viewer.trace_status.anomaly_count
                                )
                            } else {
                                "黑匣子常驻追踪中（卡顿时自动冻结前 20s + 后 5s）".to_owned()
                            };
                            ui.text(caption).text_sm().muted().truncate();
                        }
                    });
                });

                // Legacy single-frame capture & manual reconnect
                ui.separator();
                ui.with_theme(chip_theme, |ui| {
                    ui.row().w_fill().gap(6).children(|ui| {
                        if ui
                            .button(if viewer.in_flight {
                                "获取中…"
                            } else {
                                "刷新单帧"
                            })
                            .icon(IconName::Refresh)
                            .outline()
                            .small()
                            .w(Sizing::FILL)
                            .disabled(viewer.in_flight || viewer.target.is_none())
                            .tooltip("使用单帧截图方式拉取当前画面")
                            .clicked()
                            && let Some(cmd) = viewer.request_capture(None)
                        {
                            commands.push(cmd);
                        }
                        if ui
                            .button("重新连接")
                            .outline()
                            .small()
                            .w(Sizing::FILL)
                            .disabled(viewer.target.is_none())
                            .tooltip("重新协商 0-RTT USP 实时串流")
                            .clicked()
                            && let Some(cmd) = viewer.start_stream()
                        {
                            commands.push(cmd);
                        }
                    });
                });
            });
        })
        .is_some();

    viewer.popover_open = open;
    open
}

/// Renders the on-demand bottom-center floating IME input capsule when `viewer.ime_open` is true.
/// Enter submits `UiCommand::RemoteType`, Esc closes the capsule. Returns its screen rect so
/// canvas pointer handling beneath it is cleanly blocked.
pub(crate) fn render_floating_ime_pill(
    ui: &mut Ui<'_>,
    viewer: &mut RemoteViewerState,
    commands: &mut Vec<UiCommand>,
) -> Option<Rect> {
    if !viewer.ime_open {
        viewer.bottom_input_focused = false;
        viewer.ime_just_opened = false;
        return None;
    }

    if ui.key_pressed(Key::Escape) {
        viewer.ime_open = false;
        viewer.ime_just_opened = false;
        viewer.bottom_input_focused = false;
        return None;
    }

    let (win_w, _) = ui.window_size();
    let pill_w = (win_w - 24.0).clamp(240.0, 520.0);
    let left = ((win_w - pill_w) * 0.5).max(12.0);
    let theme = ui.theme();
    let pill_theme = Theme {
        radius: 10.0,
        ..theme
    };

    let ((), resp) = ui
        .row()
        .absolute()
        .left(left)
        .bottom(16)
        .w(pill_w)
        .px(10)
        .py(8)
        .gap(6)
        .rounded(14)
        .bg(theme.surface.alpha(0.98))
        .border(1, theme.border_strong)
        .shadow(16, 4, a_card_shadow())
        .items_center()
        .children_with_response(|ui| {
            ui.with_theme(pill_theme, |ui| {
                let input_resp = ui
                    .text_input(&mut viewer.type_input)
                    .placeholder("输入文本或中文，Enter 发送，Esc 关闭")
                    .w(Sizing::FILL)
                    .small()
                    .response();
                if viewer.ime_just_opened {
                    ui.focus(&input_resp);
                    viewer.ime_just_opened = false;
                }
                viewer.bottom_input_focused = input_resp.focused();

                let send_clicked = ui
                    .button("发送文本")
                    .icon(IconName::Send)
                    .primary()
                    .small()
                    .disabled(viewer.target.is_none() || viewer.type_input.is_empty())
                    .clicked();
                if (input_resp.submitted() || send_clicked)
                    && !viewer.type_input.is_empty()
                    && let Some(target) = viewer.target.clone()
                {
                    let text = std::mem::take(&mut viewer.type_input);
                    commands.push(UiCommand::RemoteType { target, text });
                    viewer.schedule_post_action_refresh();
                }

                if ui
                    .button("关闭输入框")
                    .icon(IconName::Close)
                    .icon_only()
                    .ghost()
                    .small()
                    .tooltip("关闭输入框 (Esc)")
                    .clicked()
                {
                    viewer.ime_open = false;
                    viewer.bottom_input_focused = false;
                }
            });
        });

    Some(resp.rect())
}

/// Renders the dedicated independent Remote Control & Screen Viewer window UI.
/// Renders the dedicated independent Remote Screen Viewer window (defaulting to owning keyboard
/// passthrough synchronization when focused).
#[cfg(test)]
pub(crate) fn render_viewer_window(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    viewer: &mut RemoteViewerState,
    commands: &mut Vec<UiCommand>,
) {
    render_viewer_window_with_focus(ui, snap, viewer, true, commands);
}

/// Renders the dedicated independent Remote Screen Viewer window while cooperating with concurrent
/// multi-monitor slide viewports on single-owner keyboard passthrough (`allow_kb_sync`).
#[allow(clippy::too_many_lines)]
pub(crate) fn render_viewer_window_with_focus(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    viewer: &mut RemoteViewerState,
    allow_kb_sync: bool,
    commands: &mut Vec<UiCommand>,
) {
    if let Some(cmd) = viewer.sync_target_from_snapshot(snap) {
        commands.push(cmd);
    }
    commands.extend(viewer.take_pending_control_release());
    let target_connected = match viewer.target.as_ref() {
        Some(UiTarget::Peer(id)) => snap.peer_by_id(id).is_none_or(|p| p.connected),
        _ => true,
    };
    if viewer.auto_stream_pending
        && viewer.is_remote_target()
        && target_connected
        && !viewer.transition_phase.is_in_progress()
        && !viewer.transition_phase.is_failed()
        && !viewer.is_usp_active()
        && viewer.last_error.is_none()
        && let Some(cmd) = viewer.start_stream()
    {
        commands.push(cmd);
    }
    sync_remembered_adaptive_display_profile(ui, snap, viewer, None, commands);
    if let Some(cmd) = viewer.poll_scheduled_capture(ui) {
        commands.push(cmd);
    }

    let now = Instant::now();
    // Allow double-Esc to cancel an active on-demand connecting / wake transition cleanly.
    if viewer.transition_phase.is_in_progress() && !viewer.ime_open && ui.key_pressed(Key::Escape) {
        let is_double = viewer
            .esc_last_pressed_at
            .is_some_and(|prev| now.saturating_duration_since(prev) <= Duration::from_millis(450));
        if is_double {
            viewer.esc_last_pressed_at = None;
            viewer.transition_phase = RemoteTransitionPhase::None;
            viewer.pending_return_to_local = true;
        } else {
            viewer.esc_last_pressed_at = Some(now);
        }
    }
    let file_hover_remote = handle_remote_file_drop(ui, snap, viewer, now, commands);
    let is_phone = is_phone_target(snap, viewer.target.as_ref());

    if viewer.last_window_is_phone != Some(is_phone) {
        if let Some(prev_phone) = viewer.last_window_is_phone {
            if is_phone && !prev_phone {
                ui.set_window_size(PHONE_WINDOW_DEFAULT_W, PHONE_WINDOW_DEFAULT_H);
            } else if !is_phone && prev_phone {
                ui.set_window_size(1120.0, 720.0);
            }
        }
        if is_phone && !viewer.always_on_top {
            viewer.always_on_top = true;
            ui.set_always_on_top(true);
        }
        viewer.last_window_is_phone = Some(is_phone);
    }

    let title = match (&viewer.target, is_phone) {
        (None, true) => "Unbezel — 手机小窗".to_owned(),
        (Some(t), true) => format!("Unbezel 手机小窗 — {}", t.display_label(snap.local_id())),
        (None, false) => "Unbezel — 远程画面".to_owned(),
        (Some(t), false) => format!("Unbezel 远程画面 — {}", t.display_label(snap.local_id())),
    };
    ui.set_title(&title);

    let theme = ui.theme();
    let pill_theme = Theme {
        radius: 10.0,
        ..theme
    };
    let (win_w, win_h) = ui.window_size();
    let compact = win_w < 820.0;
    let narrow_phone = is_phone && win_w < 540.0;
    let targets = build_viewer_target_options(snap, viewer.target.as_ref());
    let monitors = target_monitors_for(snap, viewer.target.as_ref());
    let display_options = build_display_options(monitors);

    let nav_reserved = if is_phone {
        PHONE_NAV_BAR_HEIGHT + 1.0
    } else {
        0.0
    };
    let stage_w = win_w.max(240.0);
    let stage_h = (win_h - VIEWER_HEADER_HEIGHT - 1.0 - nav_reserved).max(120.0);
    let stage_rect = Rect {
        x: 0.0,
        y: VIEWER_HEADER_HEIGHT + 1.0,
        w: win_w.max(1.0),
        h: (win_h - VIEWER_HEADER_HEIGHT - 1.0 - nav_reserved).max(1.0),
    };
    let allow_native_gpu_layer = !is_phone;
    let use_gpu_layer =
        viewer.can_use_native_gpu_layer(ui, allow_native_gpu_layer, stage_w, stage_h);

    let mut root_col = ui.column().w_fill().h_fill();
    if !use_gpu_layer {
        root_col = root_col.bg(Color::hex(STAGE_BACKDROP_HEX));
    }
    root_col.children(|ui| {
        // Single clean 46px light header row + 1px divider on an opaque light surface so
        // transparent GPU punch-through only applies to the video stage below.
        ui.column().w_fill().bg(theme.surface).children(|ui| {
            ui.row()
                .w_fill()
                .h(VIEWER_HEADER_HEIGHT)
                .px(if narrow_phone {
                    8
                } else if compact {
                    10
                } else {
                    14
                })
                .gap(if compact { 4 } else { 8 })
                .bg(theme.surface)
                .items_center()
                .children(|ui| {
                    ui.with_theme(pill_theme, |ui| {
                        let prev_target = viewer.target.clone();
                        if ui
                            .select(&mut viewer.target, &targets)
                            .small()
                            .w(if narrow_phone {
                                98
                            } else if compact {
                                104
                            } else {
                                164
                            })
                            .changed()
                            && viewer.target != prev_target
                        {
                            commands.extend(viewer.release_all_control_now());
                            if let Some(stop_cmd) =
                                viewer.stop_stream_for_target(prev_target.as_ref())
                            {
                                commands.push(stop_cmd);
                            }
                            viewer.display_index = 0;
                            viewer.control_enabled = viewer.is_remote_target();
                            viewer.ime_open = false;
                            viewer.ime_just_opened = false;
                            viewer.bottom_input_focused = false;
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
                                .w(if compact { 84 } else { 116 })
                                .changed()
                            && viewer.is_usp_active()
                            && let Some(cmd) = viewer.start_stream()
                        {
                            commands.push(cmd);
                        }

                        if !narrow_phone {
                            render_control_mode_segmented(ui, viewer, commands);
                        }

                        ui.spacer();

                        render_telemetry_quality_popover(ui, viewer, commands);
                        render_audio_toggle_button(ui, viewer, commands);
                        if !is_phone {
                            render_ime_toggle_button(ui, viewer);
                            render_hotkeys_menu_button(ui, snap, viewer, compact, commands);
                        }

                        if let Some(UiTarget::Peer(ref peer_id)) = viewer.target {
                            if !narrow_phone && snap.can_demote_to_physical(peer_id) {
                                let demote_btn = ui
                                    .button("放回原屏")
                                    .outline()
                                    .small()
                                    .tooltip("关闭本机画面并将键鼠无损交还对方实体显示器");
                                if demote_btn.clicked() {
                                    viewer.pending_demote_to_physical = true;
                                }
                            }
                            let slide_btn = ui
                                .button("切为滑入")
                                .icon(IconName::ArrowLeftRight)
                                .ghost()
                                .small()
                                .tooltip("将当前实时串流零断流切回全屏滑入（手机切回边缘小窗）");
                            let slide_btn = if compact || narrow_phone {
                                slide_btn.icon_only()
                            } else {
                                slide_btn
                            };
                            if slide_btn.clicked() {
                                viewer.pending_handoff_to_slide = true;
                            }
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

                        if !narrow_phone {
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
                        }
                    });
                });

            ui.separator();
        });

        // Full-height dark showcase viewport with floating status/drop banners & on-demand IME pill
        let mut overlay_rects: Vec<Rect> = Vec::new();
        let overlays_open = viewer.popover_open || viewer.hotkeys_open;

        let mut stage_stack = ui.stack().w_fill().h(Sizing::FILL);
        if !use_gpu_layer {
            stage_stack = stage_stack.bg(Color::hex(STAGE_BACKDROP_HEX));
        }
        stage_stack.children(|ui| {
            let pointer_blocked = overlays_open
                || (viewer.ime_open
                    && ui
                        .pointer()
                        .is_some_and(|(_, py)| py >= win_h - nav_reserved - 86.0));
            render_remote_frame_stage(
                ui,
                snap,
                viewer,
                stage_rect,
                stage_w,
                stage_h,
                if narrow_phone {
                    4.0
                } else if compact {
                    8.0
                } else {
                    12.0
                },
                false,
                allow_native_gpu_layer,
                pointer_blocked,
                commands,
            );

            // Top floating file-drop or stale-frame error toast inside the stage
            render_stage_top_banners(
                ui,
                snap,
                viewer,
                file_hover_remote,
                &mut overlay_rects,
                commands,
            );

            // On-demand bottom floating IME input capsule
            if let Some(ime_rect) = render_floating_ime_pill(ui, viewer, commands) {
                overlay_rects.push(ime_rect);
            }
        });

        if is_phone {
            ui.separator();
            render_phone_nav_bar(ui, viewer, commands);
        }
    });

    if allow_kb_sync {
        sync_remote_window_keyboard_passthrough(ui, viewer, commands);
    } else {
        clear_unfocused_remote_window_passthrough(viewer, commands);
    }
}

/// Clears local drag/relative-lock state on an unfocused remote window without emitting a
/// `SetRemoteWindowControl` command that would overwrite another focused viewport's active target.
pub(crate) fn clear_unfocused_remote_window_passthrough(
    viewer: &mut RemoteViewerState,
    commands: &mut Vec<UiCommand>,
) {
    if viewer.relative_pointer_lock {
        viewer.relative_pointer_lock = false;
        commands.push(UiCommand::SetRemoteWindowRelativeLock {
            target: None,
            locked: false,
        });
    }
    if let Some(target) = viewer.target.clone() {
        let (x_px, y_px) = viewer.hover_coords.unwrap_or((0.0, 0.0));
        if viewer.drag_left_down {
            viewer.drag_left_down = false;
            commands.push(UiCommand::RemoteMouseButton {
                target: target.clone(),
                x_px,
                y_px,
                button: MouseButton::Left,
                state: ButtonState::Up,
            });
        }
        if viewer.drag_middle_down {
            viewer.drag_middle_down = false;
            commands.push(UiCommand::RemoteMouseButton {
                target,
                x_px,
                y_px,
                button: MouseButton::Middle,
                state: ButtonState::Up,
            });
        }
    } else {
        viewer.drag_left_down = false;
        viewer.drag_middle_down = false;
    }
    viewer.kb_passthrough_active = false;
    viewer.kb_passthrough_target = None;
}

/// Computes the **logical** width/height plus real DPI `scale_factor` sent in
/// `SetRemoteDisplayProfile` so `unbezel_platform::display_profile` matches macOS Retina /
/// Windows `HiDPI` logical modes accurately (never multiplying logical viewport dimensions by
/// `scale_factor`).
pub(crate) fn resolve_adaptive_profile_logical_request(
    viewport_logical_w: f32,
    viewport_logical_h: f32,
    scale_factor: f32,
) -> (u32, u32, f32) {
    let w = if viewport_logical_w.is_finite() {
        viewport_logical_w.max(640.0).round() as u32
    } else {
        1280
    };
    let h = if viewport_logical_h.is_finite() {
        viewport_logical_h.max(480.0).round() as u32
    } else {
        720
    };
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor.clamp(1.0, 4.0)
    } else {
        1.0
    };
    (w, h, scale)
}

/// Resolves the DPI scale factor of the OS monitor hosting the current viewport window.
pub(crate) fn resolve_window_monitor_scale(ui: &Ui<'_>, monitor_index: Option<usize>) -> f32 {
    let monitors = ui.monitors();
    if let Some(idx) = monitor_index
        && let Some(m) = monitors.get(idx)
    {
        return m.scale.max(1.0);
    }
    if let Some((wx, wy)) = ui.window_position() {
        let (ww, wh) = ui.window_size();
        let cx = wx + ww * 0.5;
        let cy = wy + wh * 0.5;
        if let Some(m) = monitors.iter().find(|m| m.bounds.contains(cx, cy)) {
            return m.scale.max(1.0);
        }
    }
    monitors.first().map_or(1.0, |m| m.scale.max(1.0))
}

/// Emits `UiCommand::SetRemoteDisplayProfile` once per active USP stream session when a desktop
/// peer is remembered in `snap.adaptive_resolution_peers` (`viewer.adaptive_resolution_enabled`).
pub(crate) fn sync_remembered_adaptive_display_profile(
    ui: &Ui<'_>,
    snap: &AppSnapshot,
    viewer: &mut RemoteViewerState,
    monitor_index: Option<usize>,
    commands: &mut Vec<UiCommand>,
) {
    if !viewer.adaptive_resolution_enabled
        || viewer.stream_status != UspStreamStatus::Streaming
        || is_phone_target(snap, viewer.target.as_ref())
    {
        return;
    }
    let Some(UiTarget::Peer(ref peer_id)) = viewer.target else {
        return;
    };
    let Some(session_id) = viewer.active_stream_session_id else {
        return;
    };
    let key = (peer_id.clone(), viewer.display_index, session_id);
    if viewer.applied_adaptive_profile_key.as_ref() == Some(&key) {
        return;
    }
    let (vw, vh) = ui.window_size();
    let scale = resolve_window_monitor_scale(ui, monitor_index);
    let (req_w, req_h, req_scale) = resolve_adaptive_profile_logical_request(vw, vh, scale);
    viewer.applied_adaptive_profile_key = Some(key);
    commands.push(UiCommand::SetRemoteDisplayProfile {
        device_id: peer_id.clone(),
        display_index: viewer.display_index,
        width: req_w,
        height: req_h,
        scale_factor: req_scale,
        restore: false,
    });
}

/// Synchronizes OS-level physical keyboard passthrough & safety releases for an active remote window.
pub(crate) fn sync_remote_window_keyboard_passthrough(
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
    let want_kb = focused
        && viewer.is_live_control_active()
        && !viewer.bottom_input_focused
        && !viewer.ime_open;
    // Keep the remote-window pointer target alive (without sending `FocusLeave`) while live
    // control is enabled so temporary focus changes (e.g. borderless slide window activation on
    // macOS or opening the IME pill) only pause physical keyboard passthrough and never race-drop
    // subsequent mouse clicks on signed personal links.
    let desired_target = if viewer.is_live_control_active() {
        viewer.target.clone()
    } else {
        None
    };
    if want_kb != viewer.kb_passthrough_active || viewer.kb_passthrough_target != desired_target {
        viewer.kb_passthrough_active = want_kb;
        viewer.kb_passthrough_target.clone_from(&desired_target);
        commands.push(UiCommand::SetRemoteWindowControl {
            target: desired_target,
            keyboard_capture: want_kb,
        });
    }
}

/// Renders non-blocking floating drop or stale-frame error notices at the top of the stage.
#[allow(clippy::too_many_lines)]
pub(crate) fn render_stage_top_banners(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    viewer: &mut RemoteViewerState,
    file_hover_remote: bool,
    overlay_rects: &mut Vec<Rect>,
    commands: &mut Vec<UiCommand>,
) {
    if let Some(probe_cmd) = viewer.maybe_probe_windows_elevated(snap, Instant::now()) {
        commands.push(probe_cmd);
    }

    let theme = ui.theme();
    let (win_w, _) = ui.window_size();
    let banner_w = (win_w - 32.0).clamp(240.0, 560.0);
    let left = ((win_w - banner_w) * 0.5).max(16.0);

    if let Some((ref msg, _)) = viewer.drop_feedback {
        let ((), resp) = ui
            .row()
            .absolute()
            .top(12)
            .left(left)
            .w(banner_w)
            .px(12)
            .py(8)
            .gap(8)
            .rounded(12)
            .bg(Color::hex(0x172554).alpha(0.95))
            .border(1, theme.accent)
            .items_center()
            .children_with_response(|ui| {
                ui.icon(IconName::Check)
                    .size(16)
                    .text_color(Color::hex(0x93C5FD));
                ui.text(msg)
                    .text_sm()
                    .text_color(Color::hex(0xDBEAFE))
                    .w(Sizing::FILL)
                    .truncate();
            });
        overlay_rects.push(resp.rect());
    } else if file_hover_remote && let Some(ref target) = viewer.target {
        let name = target.display_label(snap.local_id());
        let tip = if viewer.is_live_control_active()
            && matches!(target, UiTarget::Peer(id) if snap.peer_by_id(id).is_some_and(|p| p.native_file_drag))
        {
            format!("拖到 {name} 的文件夹或应用，松手复制")
        } else {
            format!("松手发送到 {name} 的收件箱")
        };
        let ((), resp) = ui
            .row()
            .absolute()
            .top(12)
            .left(left)
            .w(banner_w)
            .px(12)
            .py(8)
            .gap(8)
            .rounded(12)
            .bg(Color::hex(0x1E3A8A).alpha(0.95))
            .border(1, theme.accent)
            .items_center()
            .children_with_response(|ui| {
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
        overlay_rects.push(resp.rect());
    } else if viewer.last_frame.is_some()
        && let Some(err) = viewer.last_error.clone()
    {
        let can_retry = !viewer.is_usp_active() && viewer.target.is_some();
        let mut retry_clicked = false;
        let ((), resp) = ui
            .row()
            .absolute()
            .top(12)
            .left(left)
            .w(banner_w)
            .px(12)
            .py(8)
            .gap(8)
            .rounded(12)
            .bg(Color::hex(0x3B151D).alpha(0.96))
            .border(1, Color::hex(0x7F1D1D))
            .items_center()
            .children_with_response(|ui| {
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
                if can_retry && ui.button("重新连接").primary().small().clicked() {
                    retry_clicked = true;
                }
            });
        overlay_rects.push(resp.rect());
        if retry_clicked && let Some(cmd) = viewer.start_stream() {
            commands.push(cmd);
        }
    } else if let Some((ref peer_id, ref uipi_msg, blocked_count)) = viewer.peer_uipi_warning.clone()
        && viewer
            .peer_uipi_dismissed
            .as_ref()
            .is_none_or(|(id, _)| id != peer_id)
    {
        let mut dismiss_clicked = false;
        let ((), resp) = ui
            .row()
            .absolute()
            .top(12)
            .left(left)
            .w(banner_w)
            .px(12)
            .py(8)
            .gap(8)
            .rounded(12)
            .bg(Color::hex(0x451A03).alpha(0.95))
            .border(1, Color::hex(0xD97706).alpha(0.85))
            .items_center()
            .children_with_response(|ui| {
                ui.icon(IconName::Warning)
                    .size(16)
                    .text_color(Color::hex(0xFCD34D));
                ui.text(uipi_msg)
                    .text_sm()
                    .text_color(Color::hex(0xFEF3C7))
                    .tooltip(uipi_msg)
                    .w(Sizing::FILL)
                    .truncate();
                if ui.button("知道了").outline().small().clicked() {
                    dismiss_clicked = true;
                }
            });
        overlay_rects.push(resp.rect());
        if dismiss_clicked {
            viewer.peer_uipi_dismissed = Some((peer_id.clone(), blocked_count));
        }
    }

    if viewer.latency_hud_enabled
        && let Some(ref tel) = viewer.stream_telemetry
    {
        let hud_line = format_usp_latency_hud(tel, viewer.last_slide_startup_ms);
        let max_hud_w = (win_w - 20.0).clamp(180.0, 520.0);
        let ((), resp) = ui
            .row()
            .absolute()
            .bottom(10)
            .left(10)
            .max_w(max_hud_w)
            .px(10)
            .py(5)
            .rounded(8)
            .bg(Color::hex(0x0B1020).alpha(0.84))
            .border(1, Color::hex(0x334155).alpha(0.85))
            .items_center()
            .children_with_response(|ui| {
                ui.text(hud_line)
                    .text_sm()
                    .mono()
                    .text_color(Color::hex(0xE2E8F0))
                    .truncate();
            });
        overlay_rects.push(resp.rect());
    }
}

/// Clean centered status/retry card shown when no frame is yet available.
#[allow(clippy::too_many_lines)]
pub(crate) fn render_remote_status_card(
    ui: &mut Ui<'_>,
    viewer: &mut RemoteViewerState,
    is_phone: bool,
    is_windows: bool,
    commands: &mut Vec<UiCommand>,
) {
    let stage_fg = Color::hex(0xF1F5F9);
    let stage_muted = Color::hex(0x94A3B8);
    let mut retry_stream = false;
    let mut single_frame = false;
    let mut send_cad = false;
    let device_icon = if is_phone {
        IconName::Smartphone
    } else {
        IconName::Monitor
    };

    ui.column()
        .p(20)
        .max_w(416)
        .gap(10)
        .rounded(16)
        .bg(Color::hex(0x171D2B))
        .border(1, Color::hex(0x2A3347))
        .items_center()
        .children(|ui| {
            if let RemoteTransitionPhase::Failed { ref title, ref detail } = viewer.transition_phase {
                ui.icon(IconName::Warning)
                    .size(30)
                    .text_color(Color::hex(0xFCA5A5));
                ui.text(title)
                    .font_semibold()
                    .text_color(stage_fg);
                ui.text(detail)
                    .text_sm()
                    .text_color(Color::hex(0xFECACA))
                    .aria_role(cpui::accesskit::Role::Alert)
                    .aria_label(detail);
                ui.row().pt(4).gap(8).children(|ui| {
                    if ui.button("重试").primary().small().clicked() {
                        viewer.pending_retry_connect = true;
                    }
                    if ui.button("返回本机").outline().small().clicked() {
                        viewer.pending_return_to_local = true;
                    }
                });
            } else if viewer.transition_phase == RemoteTransitionPhase::ConnectingWorkspace {
                ui.icon(device_icon)
                    .size(32)
                    .text_color(Color::hex(0x6C8CFF));
                ui.text("正在接通工作区…")
                    .font_semibold()
                    .text_color(stage_fg);
                ui.text("正在建立端到端加密通道并准备实时画面 · 按 Esc × 2 取消")
                    .text_sm()
                    .text_color(stage_muted);
                ui.row().pt(4).gap(8).children(|ui| {
                    if ui.button("返回本机").outline().small().clicked() {
                        viewer.pending_return_to_local = true;
                    }
                });
            } else if viewer.transition_phase == RemoteTransitionPhase::WakingDisplay {
                ui.icon(device_icon)
                    .size(32)
                    .text_color(Color::hex(0x6C8CFF));
                ui.text("正在唤醒远端屏幕…")
                    .font_semibold()
                    .text_color(stage_fg);
                ui.text("亮屏后将直接显示锁屏画面供解锁 · 按 Esc × 2 取消")
                    .text_sm()
                    .text_color(stage_muted);
                ui.row().pt(4).gap(8).children(|ui| {
                    if ui.button("返回本机").outline().small().clicked() {
                        viewer.pending_return_to_local = true;
                    }
                });
            } else if let Some(ref err) = viewer.last_error {
                let host_revoked = is_host_revoked_error(err);
                ui.icon(IconName::Warning)
                    .size(30)
                    .text_color(Color::hex(0xFCA5A5));
                ui.text(if host_revoked {
                    "对方已断开远程控制"
                } else if is_phone {
                    "无法连接手机小窗"
                } else {
                    "无法显示远程画面"
                })
                .font_semibold()
                .text_color(stage_fg);
                ui.text(err)
                    .text_sm()
                    .text_color(Color::hex(0xFECACA))
                    .aria_role(cpui::accesskit::Role::Alert)
                    .aria_label(err);
                if is_phone && !host_revoked {
                    ui.text("提示：手机小窗实时推流需在手机端 Unbezel 设置中启用「增强模式」。")
                        .text_sm()
                        .text_color(stage_muted);
                }
                if viewer.target.is_some() {
                    ui.row().pt(4).gap(8).children(|ui| {
                        if ui
                            .button(if host_revoked { "重新连接" } else { "重试" })
                            .primary()
                            .small()
                            .clicked()
                        {
                            retry_stream = true;
                        }
                        if is_windows
                            && viewer.control_enabled
                            && viewer.is_remote_target()
                            && !host_revoked
                            && ui
                                .button("Ctrl+Alt+Del")
                                .outline()
                                .small()
                                .tooltip("向远端 Windows 发送安全注意序列 (SendSAS) 以呼出登录框")
                                .clicked()
                        {
                            send_cad = true;
                        }
                        if !host_revoked
                            && ui
                                .button("刷新单帧")
                                .outline()
                                .small()
                                .disabled(viewer.in_flight)
                                .clicked()
                        {
                            single_frame = true;
                        }
                        if ui.button("返回本机").outline().small().clicked() {
                            viewer.pending_return_to_local = true;
                        }
                    });
                }
            } else if viewer.target.is_none() {
                ui.icon(device_icon)
                    .size(32)
                    .text_color(Color::hex(0x6C8CFF));
                ui.text("选择要查看的设备")
                    .font_semibold()
                    .text_color(stage_fg);
                ui.text("在上方选择工作空间设备即可自动开始实时画面，或先到「工作空间」添加电脑与手机。")
                    .text_sm()
                    .text_color(stage_muted);
            } else if viewer.stream_status == UspStreamStatus::Starting {
                ui.icon(device_icon)
                    .size(32)
                    .text_color(Color::hex(0x6C8CFF));
                ui.text(if is_phone {
                    "正在连接手机小窗…"
                } else {
                    "正在接通工作区…"
                })
                .font_semibold()
                .text_color(stage_fg);
                ui.text(if is_phone {
                    "正在通过手机「增强模式」加密通道同步画面 · 按 Esc × 2 取消"
                } else {
                    "正在通过加密通道同步远端屏幕与声音 · 按 Esc × 2 取消"
                })
                .text_sm()
                .text_color(stage_muted);
            } else {
                ui.icon(device_icon)
                    .size(32)
                    .text_color(Color::hex(0x6C8CFF));
                ui.text(if is_phone {
                    "手机小窗未连接"
                } else {
                    "远程画面未连接"
                })
                .font_semibold()
                .text_color(stage_fg);
                ui.text(if is_phone {
                    "确认手机已开启 Unbezel「增强模式」后，点击下方即可建立低延迟手机小窗。"
                } else {
                    "点击下方按钮立即建立低延迟加密实时串流。"
                })
                .text_sm()
                .text_color(stage_muted);
                ui.row().pt(4).gap(8).children(|ui| {
                    if ui.button("重新连接").primary().small().clicked() {
                        retry_stream = true;
                    }
                    if ui
                        .button("刷新单帧")
                        .outline()
                        .small()
                        .disabled(viewer.in_flight)
                        .clicked()
                    {
                        single_frame = true;
                    }
                });
            }
        });

    if retry_stream && let Some(cmd) = viewer.start_stream() {
        commands.push(cmd);
    }
    if send_cad && let Some(target) = viewer.target.clone() {
        commands.push(UiCommand::RemoteHotkey {
            target,
            modifiers: vec![KeyCode::ControlLeft, KeyCode::AltLeft],
            key: KeyCode::Delete,
        });
    }
    if single_frame && let Some(cmd) = viewer.request_capture(None) {
        commands.push(cmd);
    }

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
    is_phone: bool,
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
        is_phone,
        mapped,
        rx,
        ry,
        now,
    } = ctx;
    // Left mouse button real-time Down -> Drag -> Up (full drag-and-drop & text selection).
    // Keep Down and Up as independent `if` checks so a fast tap whose press and release land in
    // the same CPUI frame emits BOTH Down and Up instead of leaving the remote button stuck down.
    if hovered && snap.pressed && !viewer.drag_left_down {
        viewer.drag_left_down = true;
        viewer.drag_out_requested = false;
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
    }
    if viewer.drag_left_down && (snap.released || !snap.down || snap.cancel) {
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

    // Middle mouse button real-time Down -> Drag -> Up (independent Down/Up for same-frame clicks).
    if hovered && snap.middle_pressed && !viewer.drag_middle_down {
        viewer.drag_middle_down = true;
        commands.push(UiCommand::RemoteMouseButton {
            target: frame.target.clone(),
            x_px: rx,
            y_px: ry,
            button: MouseButton::Middle,
            state: ButtonState::Down,
        });
    }
    if viewer.drag_middle_down && (snap.middle_released || !snap.middle_down) {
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
    // On mobile phone targets, right-click maps directly to Android/Phone global Back (`返回`)
    // just like scrcpy for effortless one-hand desktop navigation.
    if hovered && (snap.secondary || secondary_clicked) {
        if let Some((_, _, lx, ly)) = mapped {
            viewer.last_click_feedback = Some((lx, ly, now));
        }
        if is_phone {
            commands.push(UiCommand::RemoteUiAction {
                target: frame.target.clone(),
                action: AgentUiAction::GlobalAction {
                    action: DeviceGlobalAction::Back,
                },
                label: "返回".to_owned(),
            });
        } else {
            push_button_click(commands, &frame.target, rx, ry, MouseButton::Right);
        }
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

#[allow(clippy::too_many_arguments)]
fn handle_frame_surface_pointer(
    ui: &mut Ui<'_>,
    resp: &cpui::Response,
    viewer: &mut RemoteViewerState,
    frame: &DecodedRemoteFrame,
    subtree_scale: f32,
    has_remote_hw_cursor: bool,
    is_phone: bool,
    pointer_blocked: bool,
    now: Instant,
    commands: &mut Vec<UiCommand>,
) {
    if !ui.dropped_files().is_empty() || ui.input().file_hover {
        return;
    }
    let snap = SurfacePointerSnapshot::from_ui(ui);
    let active_drag = viewer.drag_left_down || viewer.drag_middle_down;
    let hovered = !pointer_blocked && resp.hovered();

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

    // Only show a local crosshair cursor when no remote hardware cursor bitmap is active.
    if hovered && !has_remote_hw_cursor {
        ui.set_cursor(CursorIcon::Crosshair);
    }

    let (rx, ry) = mapped
        .map(|(x, y, _, _)| (x, y))
        .or(viewer.hover_coords)
        .unwrap_or((frame.logical_origin_x, frame.logical_origin_y));

    // Real-time continuous pointer warp (hover & drag, sub-pixel dedup).
    // Keep desktop & active drags at ~125 Hz (`POINTER_WARP_MIN_INTERVAL`), and passive phone hover
    // at ~60 Hz (`16 ms`) so Android's in-device cursor follows smoothly without overwhelming
    // Accessibility overlay redraws.
    let moved_enough = viewer.last_pointer_warp_pos.is_none_or(|(px, py)| {
        (rx - px).abs() >= POINTER_WARP_MIN_DELTA_PX || (ry - py).abs() >= POINTER_WARP_MIN_DELTA_PX
    });
    let warp_interval = if is_phone && !active_drag {
        Duration::from_millis(16)
    } else {
        POINTER_WARP_MIN_INTERVAL
    };
    let throttle_elapsed = viewer
        .last_pointer_warp_at
        .is_none_or(|t| now.saturating_duration_since(t) >= warp_interval);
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
            secondary_clicked: hovered && resp.secondary_clicked(),
            is_phone,
            mapped,
            rx,
            ry,
            now,
        },
        commands,
    );

    // Keep repainting smoothly at 60 Hz while a button is held or click feedback ripple is active
    // so release transitions never stall waiting on idle 120 ms drawer ticks or static video frames.
    if viewer.drag_left_down || viewer.drag_middle_down || viewer.last_click_feedback.is_some() {
        ui.request_repaint_after(Duration::from_millis(16));
    }
}

fn route_native_drag(
    ui: &Ui<'_>,
    snap: &AppSnapshot,
    viewer: &mut RemoteViewerState,
    frame: &DecodedRemoteFrame,
    rect: Rect,
    scale: f32,
    commands: &mut Vec<UiCommand>,
) {
    let UiTarget::Peer(id) = &frame.target else {
        return;
    };
    if viewer.target.as_ref() != Some(&frame.target) {
        return;
    }
    let Some(peer) = snap
        .peer_by_id(id)
        .filter(|p| p.native_file_drag && p.connected)
    else {
        return;
    };
    let inside = ui
        .pointer()
        .filter(|&(x, y)| x >= rect.x && y >= rect.y && x < rect.x + rect.w && y < rect.y + rect.h);
    let generation = peer.generation;
    if !ui.dropped_files().is_empty() {
        let Some((recipient, pinned, true)) = viewer.drop_peer.take() else {
            return;
        };
        if pinned == generation
            && snap.file_recipient(id).as_ref() == Some(&recipient)
            && let Some((x_px, y_px, ..)) =
                inside.and_then(|pos| map_frame_pointer_to_desktop(pos, rect, scale, frame))
        {
            commands.push(UiCommand::DropOnViewer {
                recipient,
                generation,
                paths: ui.dropped_files().to_vec(),
                x_px,
                y_px,
            });
            viewer.drop_feedback = Some(("已请求在远端落点复制".into(), Instant::now()));
        }
    } else if viewer.drag_left_down
        && ui.input().down
        && !ui.input().cancel
        && inside.is_none()
        && !viewer.drag_out_requested
        && let Some(recipient) = snap.file_recipient(id)
    {
        viewer.drag_out_requested = true;
        commands.push(UiCommand::DragOutOfViewer {
            recipient,
            generation,
        });
    }
}

/// Shared interactive remote frame stack: draws the decoded remote frame (or leaves a transparent
/// punch-through when presented by the native macOS `CALayer`), renders optional hardware cursor
/// overlay (suppressing synthetic cursor clutter when active), and routes pointer/scroll events.
///
/// Returns the layout `Rect` of the interactive remote video surface (if laid out).
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_remote_frame_stack(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    viewer: &mut RemoteViewerState,
    frame: &DecodedRemoteFrame,
    draw_w: f32,
    draw_h: f32,
    render_cpu_bitmap: bool,
    pointer_blocked: bool,
    commands: &mut Vec<UiCommand>,
) -> Option<Rect> {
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

    let accent = ui.theme().accent;
    let accent_fg = ui.theme().accent_foreground;
    let subtree_scale = ui.subtree_scale();
    let alt_text = format!(
        "{} 远端实时画面",
        frame.target.display_label(snap.local_id())
    );

    let remote_cursor_draw = compute_remote_cursor_draw(viewer, frame, draw_w, draw_h);
    let has_remote_hw_cursor = remote_cursor_draw.is_some();
    let draw_synthetic =
        should_draw_synthetic_cursor(has_remote_hw_cursor, viewer.is_live_control_active());
    let hover_for_paint = if draw_synthetic && !pointer_blocked {
        viewer.hover_local_pos
    } else {
        None
    };
    let ripple_for_paint = if draw_synthetic { click_ripple } else { None };

    let mut overlay_resp = None;
    ui.stack().w(draw_w).h(draw_h).children(|ui| {
        if render_cpu_bitmap {
            if let Some(bmp) = frame
                .bitmap_if_ready()
                .cloned()
                .or_else(|| viewer.last_cpu_bitmap.clone())
            {
                ui.image(&bmp).size(draw_w, draw_h).alt(&alt_text);
            } else if frame.gpu_surface.is_some() && viewer.is_usp_active() {
                // `CpuScaled` presentation was already published before rendering; wait 1 frame
                // for the background USP receiver worker to deliver pre-scaled CPU RGBA instead
                // of stalling the UI thread on synchronous GPU readback.
                ui.request_repaint_after(Duration::from_millis(16));
            }
        }
        if let Some((ref bmp, cx, cy, cw, ch)) = remote_cursor_draw {
            ui.container(Style::column().absolute().left(cx).top(cy).w(cw).h(ch))
                .children(|ui| {
                    ui.image(bmp).size(cw, ch);
                });
        }
        let resp = ui.canvas(draw_w, draw_h).track_pointer().paint(move |p| {
            paint_cursor_overlay(p, hover_for_paint, ripple_for_paint, accent, accent_fg);
        });
        overlay_resp = Some(resp);
    });

    let is_phone = is_phone_target(snap, Some(&frame.target));
    let video_rect = overlay_resp.as_ref().map(cpui::Response::rect);
    if let Some(resp) = overlay_resp {
        if !pointer_blocked && !is_phone && viewer.is_live_control_active() {
            route_native_drag(
                ui,
                snap,
                viewer,
                frame,
                resp.rect(),
                subtree_scale,
                commands,
            );
        }
        handle_frame_surface_pointer(
            ui,
            &resp,
            viewer,
            frame,
            subtree_scale,
            has_remote_hw_cursor,
            is_phone,
            pointer_blocked,
            now,
            commands,
        );
    }
    video_rect
}

/// Shared centered remote stage used by both `remote_viewer.rs` and `slide_viewport.rs`.
///
/// Automatically frames portrait/mobile streams on landscape displays inside a sleek rounded
/// phone card over a subtly dimmed backdrop instead of awkward black letterbox bars.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn render_remote_frame_stage(
    ui: &mut Ui<'_>,
    snap: &AppSnapshot,
    viewer: &mut RemoteViewerState,
    stage_rect: Rect,
    stage_w: f32,
    stage_h: f32,
    pad: f32,
    translucent_portrait_backdrop: bool,
    allow_native_gpu_layer: bool,
    pointer_blocked: bool,
    commands: &mut Vec<UiCommand>,
) {
    let is_phone = is_phone_target(snap, viewer.target.as_ref());
    let is_windows = target_platform_for(snap, viewer.target.as_ref()) == Platform::Windows;
    if let Some(left) = viewer.expire_held_frame(Instant::now()) {
        ui.request_repaint_after(left);
    }
    let Some(frame) = viewer.last_frame.clone() else {
        viewer.hide_native_video_layer();
        let pre_first_frame_pres = if viewer.is_usp_active()
            && let Some((est_w, est_h)) = viewer.accepted_stream_dims.or_else(|| {
                estimate_target_display_pixels(snap, viewer.target.as_ref(), viewer.display_index)
            }) {
            let portrait = is_portrait_frame_on_landscape_host(est_w, est_h, stage_w, stage_h);
            if viewer.wants_native_gpu_layer(
                ui,
                allow_native_gpu_layer,
                est_w,
                est_h,
                stage_w,
                stage_h,
            ) {
                Some(UspViewerPresentation::NativeGpuLayer)
            } else {
                let (dw, dh) = if portrait {
                    compute_portrait_card_size(est_w, est_h, stage_w, stage_h, ui.scale_factor())
                } else {
                    let max_w = (stage_w - pad * 2.0).max(120.0);
                    let max_h = (stage_h - pad * 2.0).max(80.0);
                    compute_fitted_surface_size(est_w, est_h, max_w, max_h, ui.scale_factor())
                };
                compute_viewer_target_physical_size(dw, dh, None, ui.scale_factor())
                    .map(|(width, height)| UspViewerPresentation::CpuScaled { width, height })
            }
        } else {
            None
        };
        viewer.sync_usp_viewer_presentation(pre_first_frame_pres);
        ui.column()
            .w_fill()
            .h_fill()
            .p(pad)
            .items_center()
            .justify_center()
            .bg(Color::hex(STAGE_BACKDROP_HEX))
            .children(|ui| {
                render_remote_status_card(ui, viewer, is_phone, is_windows, commands);
            });
        return;
    };

    let (bw, bh) = (frame.width.max(1), frame.height.max(1));
    let portrait_card = is_portrait_frame_on_landscape_host(bw, bh, stage_w, stage_h);

    if portrait_card {
        viewer.hide_native_video_layer();
        let (draw_w, draw_h) =
            compute_portrait_card_size(bw, bh, stage_w, stage_h, ui.scale_factor());
        let pre_target_px =
            compute_viewer_target_physical_size(draw_w, draw_h, None, ui.scale_factor());
        // Publish explicit `CpuScaled` BEFORE rendering fallback frames so the background
        // receiver worker switches out of `NativeGpuLayer` immediately with zero UI readback.
        let pre_pres = if viewer.is_usp_active() {
            pre_target_px.map(|(width, height)| UspViewerPresentation::CpuScaled { width, height })
        } else {
            None
        };
        viewer.sync_usp_viewer_presentation(pre_pres);
        let backdrop = if translucent_portrait_backdrop {
            Color::hex(0x0B0F1A).alpha(0.76)
        } else {
            Color::hex(STAGE_BACKDROP_HEX)
        };
        let mut laid_out_rect = None;
        ui.column()
            .w_fill()
            .h_fill()
            .bg(backdrop)
            .items_center()
            .justify_center()
            .children(|ui| {
                // Sleek rounded phone-frame card with subtle hardware bezel & ambient shadow
                ui.column()
                    .px(10)
                    .pt(14)
                    .pb(12)
                    .gap(8)
                    .rounded(28)
                    .bg(Color::hex(0x161B26))
                    .border(1, Color::hex(0x334155).alpha(0.75))
                    .shadow(28, 10, Color::hex(0x020617).alpha(0.55))
                    .items_center()
                    .children(|ui| {
                        // Subtle top speaker micro-capsule
                        ui.row()
                            .w(42)
                            .h(4)
                            .rounded(2)
                            .bg(Color::hex(0x334155).alpha(0.7))
                            .children(|_| {});
                        ui.container(
                            Style::column()
                                .w(draw_w)
                                .h(draw_h)
                                .rounded(18)
                                .overflow_hidden()
                                .bg(Color::hex(0x090C12)),
                        )
                        .children(|ui| {
                            laid_out_rect = render_remote_frame_stack(
                                ui,
                                snap,
                                viewer,
                                &frame,
                                draw_w,
                                draw_h,
                                true,
                                pointer_blocked,
                                commands,
                            );
                        });
                    });
            });
        let pres = if viewer.is_usp_active() {
            compute_viewer_target_physical_size(draw_w, draw_h, laid_out_rect, ui.scale_factor())
                .map(|(width, height)| UspViewerPresentation::CpuScaled { width, height })
        } else {
            None
        };
        viewer.sync_usp_viewer_presentation(pres);
    } else {
        let max_w = (stage_w - pad * 2.0).max(120.0);
        let max_h = (stage_h - pad * 2.0).max(80.0);
        let (draw_w, draw_h) = compute_fitted_surface_size(bw, bh, max_w, max_h, ui.scale_factor());
        let computed_video_rect = Rect {
            x: stage_rect.x + ((stage_rect.w - draw_w) * 0.5).max(0.0),
            y: stage_rect.y + ((stage_rect.h - draw_h) * 0.5).max(0.0),
            w: draw_w,
            h: draw_h,
        };
        let wants_gpu_layer =
            viewer.wants_native_gpu_layer(ui, allow_native_gpu_layer, bw, bh, stage_w, stage_h);
        let gpu_layer_active = if wants_gpu_layer && let Some(ref surf) = frame.gpu_surface {
            if viewer.sync_native_video_layer(ui, stage_rect, computed_video_rect, surf.as_ref()) {
                true
            } else {
                viewer.native_gpu_layer_failed = true;
                false
            }
        } else {
            viewer.hide_native_video_layer();
            false
        };

        let pre_target_px = (!gpu_layer_active)
            .then(|| compute_viewer_target_physical_size(draw_w, draw_h, None, ui.scale_factor()))
            .flatten();
        // Publish presentation mode BEFORE rendering fallback frames so entering a slide animation
        // or losing the native compositor layer immediately requests background CPU scaling without
        // any synchronous UI-thread GPU readback.
        let pre_pres = if !viewer.is_usp_active() {
            None
        } else if viewer.wants_native_gpu_layer(
            ui,
            allow_native_gpu_layer,
            bw,
            bh,
            stage_w,
            stage_h,
        ) {
            Some(UspViewerPresentation::NativeGpuLayer)
        } else {
            pre_target_px.map(|(width, height)| UspViewerPresentation::CpuScaled { width, height })
        };
        viewer.sync_usp_viewer_presentation(pre_pres);

        let mut stage_col = ui
            .column()
            .w_fill()
            .h_fill()
            .p(pad)
            .items_center()
            .justify_center();
        if !gpu_layer_active {
            stage_col = stage_col.bg(Color::hex(STAGE_BACKDROP_HEX));
        }
        let laid_out_rect = stage_col.children(|ui| {
            render_remote_frame_stack(
                ui,
                snap,
                viewer,
                &frame,
                draw_w,
                draw_h,
                !gpu_layer_active,
                pointer_blocked,
                commands,
            )
        });
        if gpu_layer_active
            && let Some(r) = laid_out_rect
            && r.w > 1.0
            && r.h > 1.0
            && (r.w - draw_w).abs() < 1.0
            && (r.h - draw_h).abs() < 1.0
            && ((r.x - computed_video_rect.x).abs() > 0.25
                || (r.y - computed_video_rect.y).abs() > 0.25)
            && let Some(ref surf) = frame.gpu_surface
            && !viewer.sync_native_video_layer(ui, stage_rect, r, surf.as_ref())
        {
            viewer.native_gpu_layer_failed = true;
        }

        let desired_pres = if !viewer.is_usp_active() {
            None
        } else if viewer.wants_native_gpu_layer(
            ui,
            allow_native_gpu_layer,
            bw,
            bh,
            stage_w,
            stage_h,
        ) {
            Some(UspViewerPresentation::NativeGpuLayer)
        } else {
            compute_viewer_target_physical_size(draw_w, draw_h, laid_out_rect, ui.scale_factor())
                .map(|(width, height)| UspViewerPresentation::CpuScaled { width, height })
        };
        viewer.sync_usp_viewer_presentation(desired_pres);
    }
}

#[cfg(test)]
static VIEWER_PRESENTATION_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
std::thread_local! {
    static IN_VIEWER_PRESENTATION_EXCLUSIVE_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn acquire_viewer_presentation_test_sync() -> Option<std::sync::MutexGuard<'static, ()>> {
    if IN_VIEWER_PRESENTATION_EXCLUSIVE_TEST.with(std::cell::Cell::get) {
        None
    } else {
        Some(
            VIEWER_PRESENTATION_TEST_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

#[cfg(test)]
struct ExclusiveViewerPresentationTestGuard {
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for ExclusiveViewerPresentationTestGuard {
    fn drop(&mut self) {
        IN_VIEWER_PRESENTATION_EXCLUSIVE_TEST.with(|flag| flag.set(false));
    }
}

#[cfg(test)]
fn lock_global_viewer_presentation_for_test() -> ExclusiveViewerPresentationTestGuard {
    let guard = VIEWER_PRESENTATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    IN_VIEWER_PRESENTATION_EXCLUSIVE_TEST.with(|flag| flag.set(true));
    ExclusiveViewerPresentationTestGuard { _guard: guard }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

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
            .unwrap_or_else(|| panic!("missing button {label:?}"));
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
    fn small_viewer_keeps_single_row_controls_in_reach_without_debug_clutter() {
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
        for label in ["可控制", "仅查看", "画质", "文本输入", "快捷键", "置顶", "全屏"] {
            let rect = nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("missing {label}"));
            assert!(
                rect.x0 >= 0. && rect.x1 <= 640. && rect.y0 >= 0. && rect.y1 <= 420.,
                "{label} at {rect:?}"
            );
            // Every header control sits neatly inside the single 46px header row.
            assert!(
                rect.y1 <= VIEWER_HEADER_HEIGHT as f64 + 1.0,
                "{label} fell out of single 46px header row: {rect:?}"
            );
        }
        // Removed debug / engineering-dashboard buttons must no longer appear to normal users.
        for removed in ["预览本机画面", "开启极速串流", "停止串流", "发送文本"] {
            assert!(
                !nodes.iter().any(|(_, n)| n.label() == Some(removed)),
                "deprecated button {removed:?} should not appear in default view"
            );
        }
        // Device picker must not expose "（本机调试）".
        let options = build_viewer_target_options(&AppSnapshot::default(), None);
        assert!(
            options.iter().all(|(_, lbl)| !lbl.contains("本机调试")),
            "viewer target picker must not expose local debug entry: {options:?}"
        );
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
        app.0.last_frame = Some(DecodedRemoteFrame::from_bitmap(
            UiTarget::Local,
            bitmap,
            160,
            100,
            160,
            100,
            0,
            0.0,
            0.0,
            1024,
            Instant::now(),
        ));
        app.0.last_error = Some("刷新失败：连接已超时，请重试".to_owned());

        let mut ctx = cpui::Context::new(crate::unbezel_theme());
        let mut surface = cpui::Offscreen::new(640., 420., 1.).unwrap();
        for _ in 0..3 {
            ctx.frame(&mut surface, &mut app);
        }
        let nodes = ctx.accessibility().nodes;
        for label in [
            "刷新失败：连接已超时，请重试",
            "重新连接",
            "画质",
            "文本输入",
            "快捷键",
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
    fn usp_streaming_single_header_telemetry_popover_and_zero_copy_rgba_frame_stay_in_bounds() {
        #[derive(Default)]
        struct ViewerTest(RemoteViewerState, Vec<UiCommand>);
        impl cpui::App for ViewerTest {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                render_viewer_window(ui, &AppSnapshot::default(), &mut self.0, &mut self.1);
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
        assert!(
            !enable_audio,
            "local self-preview must not request loopback audio"
        );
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
            ..StreamTelemetrySnapshot::default()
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
            gpu_surface: None,
            telemetry: telemetry.clone(),
        });
        assert_eq!(app.0.stream_status, UspStreamStatus::Streaming);
        assert_eq!(
            app.0
                .last_frame
                .as_ref()
                .expect("stored")
                .bitmap_if_ready()
                .expect("cpu bitmap ready")
                .rgba()
                .as_ptr(),
            src_ptr,
            "Bitmap::from_rgba must share Arc<[u8]> with zero extra copy"
        );

        let expected_compact = format_usp_telemetry_compact(&telemetry);
        let expected_badge = format_usp_telemetry_badge(&telemetry);
        let secondary = format_usp_telemetry_secondary(&telemetry, true);
        let detail = format_usp_telemetry_detail(&telemetry);
        assert_eq!(expected_compact, "60 fps · 1.2 ms");
        assert_eq!(expected_badge, "60 fps · 4.2 Mbps · 1.2 ms");
        assert_eq!(secondary, "FEC 3 · 静默 25% · 准备 240 µs");
        assert!(
            detail.contains("混合自适应 (UDP)")
                && detail.contains("FEC 恢复 3")
                && detail.contains("240 µs")
        );

        // 1. Compact 640x420 and standard 1120x720@2x single-row header bounds checks.
        assert_labels_in_bounds(
            &mut app,
            640.,
            420.,
            1.,
            &[
                "可控制",
                "仅查看",
                expected_compact.as_str(),
                "文本输入",
                "快捷键",
                "置顶",
                "全屏",
            ],
        );
        assert_labels_in_bounds(
            &mut app,
            1120.,
            720.,
            2.,
            &[
                "可控制",
                "仅查看",
                expected_compact.as_str(),
                "文本输入",
                "快捷键",
                "置顶",
                "全屏",
            ],
        );

        // 2. Clicking telemetry pill opens the quality/mode/resolution/diagnostics popover.
        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(960., 600., 1.).unwrap();
        ctx.frame(&mut surface, &mut app);
        click_label(&mut ctx, &mut surface, &mut app, expected_compact.as_str());
        assert!(app.0.popover_open, "telemetry popover must open on click");

        let nodes = ctx.accessibility().nodes;
        for label in [
            "混合自适应",
            "极速视频",
            "锐利办公",
            "原生 4K",
            "2K 2560",
            "轻量 1600",
            "刷新单帧",
            "重新连接",
        ] {
            let rect = nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("missing popover item {label:?}"));
            assert!(
                rect.x0 >= 0.0 && rect.x1 <= 960.0 && rect.y0 >= 0.0 && rect.y1 <= 600.0,
                "popover item {label:?} out of bounds: {rect:?}"
            );
        }
    }

    #[test]
    fn hidpi_surface_fitting_pointer_mapping_and_resolution_presets() {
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

        // Verify portrait mobile framing detection & sizing.
        assert!(is_portrait_frame_on_landscape_host(
            1179, 2556, 1440.0, 900.0
        ));
        assert!(!is_portrait_frame_on_landscape_host(
            1920, 1080, 1440.0, 900.0
        ));
        let (pw, ph) = compute_portrait_card_size(1179, 2556, 1440.0, 900.0, 2.0);
        assert!(pw < ph && ph < 900.0 && pw < 1440.0);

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
            gpu_surface: None,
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
                ..StreamTelemetrySnapshot::default()
            },
        });
        assert!(viewer.last_frame.is_none());

        let stop_on_switch = viewer.select_target(UiTarget::Peer("win-b".to_owned()));
        assert!(matches!(
            stop_on_switch,
            Some(UiCommand::StopUspStream {
                session_id: Some(7)
            })
        ));
        assert_eq!(viewer.stream_status, UspStreamStatus::Idle);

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
    fn path_upgrade_reoffers_current_viewer_only_and_revocation_stops_it() {
        let mut v = RemoteViewerState::default();
        let peer = UiTarget::Peer("test".into());
        v.select_target(peer.clone());
        v.display_index = 1;
        v.stream_mode = UspStreamMode::UltraLowLatencyVideo;
        v.audio_enabled = true;
        v.resolution_preset = StreamResolutionPreset::Standard1600;
        v.start_stream().unwrap();
        let first = v.active_stream_request_id;
        let upgrade = || Some(unbezel_runtime::hub::USP_PATH_UPGRADED.to_owned());
        v.on_usp_stopped(first, Some(41), &peer, upgrade(), true);
        assert!(v.auto_stream_pending && v.control_suspended_by_stop && v.last_error.is_none());
        assert!(matches!(
            v.start_stream(),
            Some(UiCommand::StartUspStream {
                display_index: 1,
                mode: UspStreamMode::UltraLowLatencyVideo,
                max_width: 1600,
                enable_audio: true,
                ..
            })
        ));
        let second = v.active_stream_request_id;
        assert_ne!(first, second);
        v.on_usp_started(second, 42, &peer, v.stream_mode);
        v.on_usp_stopped(first, Some(41), &peer, upgrade(), true);
        assert!(!v.auto_stream_pending && v.is_usp_active());
        v.on_usp_stopped(
            second,
            Some(42),
            &peer,
            Some("permission_revoked".into()),
            true,
        );
        assert!(!v.auto_stream_pending && !v.is_usp_active());
        v.on_usp_stopped(second, Some(42), &peer, upgrade(), true);
        assert!(!v.auto_stream_pending);
    }

    #[test]
    fn path_upgrade_keeps_the_picture_without_control_until_the_next_frame() {
        let peer = UiTarget::Peer("test".into());
        let streaming = || {
            let mut v = RemoteViewerState::default();
            v.select_target(peer.clone());
            v.start_stream().unwrap();
            show_test_frame(&mut v, &peer, 41);
            assert!(v.is_live_control_active());
            v
        };
        let stop = |v: &mut RemoteViewerState, session: u64, reason: &str| {
            let request = v.active_stream_request_id;
            v.on_usp_stopped(request, Some(session), &peer, Some(reason.to_owned()), true);
        };
        let upgraded = unbezel_runtime::hub::USP_PATH_UPGRADED;

        let mut v = streaming();
        stop(&mut v, 41, upgraded);
        assert!(v.last_frame.is_some() && !v.is_live_control_active());
        v.start_stream().unwrap();
        assert!(v.last_frame.is_some() && !v.is_live_control_active());
        show_test_frame(&mut v, &peer, 42);
        assert!(v.is_live_control_active());
        assert_eq!(
            v.expire_held_frame(Instant::now() + HELD_FRAME_TIMEOUT),
            None
        );
        assert!(v.last_frame.is_some(), "a live picture never expires");

        // The stream does not come back: first too late, then refused.
        let mut v = streaming();
        stop(&mut v, 41, upgraded);
        assert!(v.expire_held_frame(Instant::now()).is_some());
        assert!(v.last_frame.is_some());
        v.expire_held_frame(Instant::now() + HELD_FRAME_TIMEOUT);
        assert!(v.last_frame.is_none());

        let mut v = streaming();
        stop(&mut v, 41, upgraded);
        v.start_stream().unwrap();
        let request = v.active_stream_request_id;
        v.on_usp_stopped(
            request,
            None,
            &peer,
            Some("permission_revoked".into()),
            true,
        );
        assert!(v.last_frame.is_none() && !v.is_live_control_active());
    }

    fn show_test_frame(v: &mut RemoteViewerState, target: &UiTarget, session_id: u64) {
        v.on_usp_started(
            v.active_stream_request_id,
            session_id,
            target,
            v.stream_mode,
        );
        v.on_usp_frame(UspUiFrame {
            request_id: v.active_stream_request_id,
            session_id,
            target: target.clone(),
            width: 4,
            height: 4,
            logical_width: 4,
            logical_height: 4,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::from(vec![0xBB; 4 * 4 * 4]),
            gpu_surface: None,
            telemetry: StreamTelemetrySnapshot {
                session_id,
                ..StreamTelemetrySnapshot::default()
            },
        });
    }

    #[test]
    fn path_upgrade_and_errors_clear_connecting_workspace_without_deadlocking_reoffer() {
        // Reproduces cold-start WAN edge-slide / on-demand connect where Relay -> P2P upgrades
        // BEFORE the first frame arrives: `ConnectingWorkspace` must clear so `auto_stream_pending`
        // immediately re-offers over the upgraded P2P path instead of hanging on "正在接通工作区…".
        let mut v = RemoteViewerState::default();
        let peer = UiTarget::Peer("mac-peer".into());
        v.target = Some(peer.clone());
        let min_req = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        v.begin_pending_hub_prewarm_attempt(min_req);
        v.transition_phase = RemoteTransitionPhase::ConnectingWorkspace;
        let prewarm_req = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        v.on_usp_stopped(
            prewarm_req,
            Some(9001),
            &peer,
            Some(unbezel_runtime::hub::USP_PATH_UPGRADED.to_owned()),
            true,
        );
        assert_eq!(v.transition_phase, RemoteTransitionPhase::None);
        assert!(v.auto_stream_pending);
        assert!(v.last_error.is_none());
        assert!(v.start_stream().is_some());

        // Real stream errors before frame 0 must also clear ConnectingWorkspace to reveal last_error.
        let req2 = v.active_stream_request_id;
        v.transition_phase = RemoteTransitionPhase::ConnectingWorkspace;
        v.on_usp_stopped(req2, None, &peer, Some("user_denied".into()), true);
        assert_eq!(v.transition_phase, RemoteTransitionPhase::None);
        assert_eq!(v.last_error.as_deref(), Some("user_denied"));
        assert!(!v.auto_stream_pending);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn usp_stream_rapid_stop_start_and_mode_switch_ignore_stale_events() {
        let mut viewer = RemoteViewerState::default();
        let peer = UiTarget::Peer("mac-remote".to_owned());
        viewer.select_target(peer.clone());

        let UiCommand::StartUspStream {
            request_id: req1, ..
        } = viewer.start_stream().unwrap()
        else {
            panic!("expected StartUspStream");
        };
        viewer.on_usp_started(req1, 10, &peer, UspStreamMode::HybridAdaptive);
        assert_eq!(viewer.stream_status, UspStreamStatus::Streaming);
        assert_eq!(viewer.active_stream_session_id, Some(10));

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
            ..StreamTelemetrySnapshot::default()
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
            gpu_surface: None,
            telemetry: stale_tel.clone(),
        });
        viewer.on_usp_telemetry(req1, &peer, stale_tel);
        assert_eq!(viewer.active_stream_session_id, None);
        assert!(viewer.last_frame.is_none());
        assert!(viewer.stream_telemetry.is_none());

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
            ..StreamTelemetrySnapshot::default()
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
            gpu_surface: None,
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

        let mut snap = AppSnapshot::default();
        let dev = DeviceInfo::new(
            DeviceId::new(id),
            format!("{id} Desktop"),
            platform,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
            DeviceCapabilities::desktop_full(),
        );
        let mut peer = crate::state::test_hub_peer(
            dev,
            "aa11bb22cc33dd44ee55ff6600112233445566778899aabbccddeeff00112233",
            500.0,
            0.0,
            true,
        );
        peer.rtt_ms = 1.5;
        peer.monitors = monitors;
        snap.connected_peers.push(peer);
        snap
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn remote_control_multi_display_offset_scroll_and_read_only_guard() {
        let frame = DecodedRemoteFrame::from_bitmap(
            UiTarget::Peer("win-studio".into()),
            Bitmap::from_rgba(160, 90, Arc::<[u8]>::from(vec![0xFF; 160 * 90 * 4])).unwrap(),
            160,
            90,
            1920,
            1080,
            1,
            2560.0,
            180.0,
            160 * 90 * 4,
            Instant::now(),
        );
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

        let (sx, sy) = convert_cpui_scroll_to_remote(36.0, 72.0, false).unwrap();
        assert!((sx - 1.0).abs() < 0.01 && (sy + 2.0).abs() < 0.01);
        let (_, sy_notch) = convert_cpui_scroll_to_remote(0.0, -10.0, true).unwrap();
        assert!((sy_notch - 1.0).abs() < 0.01);
        assert!(convert_cpui_scroll_to_remote(0.0, 0.0, false).is_none());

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
        app.viewer
            .select_target(UiTarget::Peer("win-studio".into()));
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
            gpu_surface: None,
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
                ..StreamTelemetrySnapshot::default()
            },
        });

        assert_labels_in_bounds(
            &mut app,
            640.,
            420.,
            1.,
            &["屏2 1920×1080", "可控制", "仅查看", "声音", "文本输入", "快捷键"],
        );
        assert_labels_in_bounds(
            &mut app,
            1120.,
            720.,
            2.,
            &["屏2 1920×1080", "可控制", "仅查看", "声音", "文本输入", "快捷键"],
        );

        // Focused remote window automatically engaged SetRemoteWindowControl(kb=true).
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::SetRemoteWindowControl {
                target: Some(UiTarget::Peer(id)),
                keyboard_capture: true,
            } if id == "win-studio"
        )));

        // Switching to read-only ("仅看") immediately releases keyboard capture & active drags.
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
            gpu_surface: None,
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
                ..StreamTelemetrySnapshot::default()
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
        assert!(
            app.commands
                .iter()
                .any(|c| matches!(c, UiCommand::RemotePointerMove { .. }))
        );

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

        app.commands.clear();
        app.snap.connected_peers[0].native_file_drag = true;
        app.snap.connected_peers[0].generation = 7;
        ctx.input.pointer = Some((575., 385.));
        ctx.frame(&mut surface, &mut app);
        ctx.input.file_hover = true;
        ctx.frame(&mut surface, &mut app);
        ctx.input.file_hover = false;
        ctx.input.dropped = vec!["/tmp/drag.pdf".into()];
        ctx.frame(&mut surface, &mut app);
        assert!(app.commands.iter().any(|c| matches!(c,
            UiCommand::DropOnViewer { recipient, generation: 7, x_px, y_px, .. }
                if recipient.id == "win-peer" && *x_px > 0. && *y_px > 0.
        )));
        assert!(
            !app.commands
                .iter()
                .any(|c| matches!(c, UiCommand::SendFiles { .. }))
        );

        app.commands.clear();
        ctx.input.file_hover = true;
        ctx.frame(&mut surface, &mut app);
        app.snap.connected_peers[0].generation = 8;
        ctx.input.file_hover = false;
        ctx.input.dropped = vec!["/tmp/stale.pdf".into()];
        ctx.frame(&mut surface, &mut app);
        assert!(!app.commands.iter().any(|c| matches!(
            c,
            UiCommand::SendFiles { .. } | UiCommand::DropOnViewer { .. }
        )));
        ctx.input.file_hover = true;
        ctx.frame(&mut surface, &mut app);
        app.snap.connected_peers[0].native_file_drag = false;
        ctx.input.file_hover = false;
        ctx.input.dropped = vec!["/tmp/revoked.pdf".into()];
        ctx.frame(&mut surface, &mut app);
        assert!(!app.commands.iter().any(|c| matches!(
            c,
            UiCommand::SendFiles { .. } | UiCommand::DropOnViewer { .. }
        )));
        app.snap.connected_peers[0].native_file_drag = true;
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut surface, &mut app);
        ctx.input.pressed = false;
        ctx.input.pointer = Some((-1., 230.));
        for _ in 0..2 {
            ctx.frame(&mut surface, &mut app);
        }
        assert_eq!(
            app.commands
                .iter()
                .filter(|cmd| matches!(cmd, UiCommand::DragOutOfViewer { generation: 8, .. }))
                .count(),
            1
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn hardware_cursor_suppresses_synthetic_overlay_and_audio_mute_is_instant() {
        use crate::backend::UspUiCursorShape;

        assert!(!should_draw_synthetic_cursor(true, true));
        assert!(should_draw_synthetic_cursor(false, true));
        assert!(should_draw_synthetic_cursor(false, false));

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
        assert!(
            enable_audio,
            "remote stream must request 5ms audio by default"
        );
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
            ..StreamTelemetrySnapshot::default()
        };
        assert!(format_usp_telemetry_detail(&tel).contains("音频 150 帧 (PLC 2)"));
        assert!(format_usp_telemetry_detail(&tel).contains(gpu_cas_label()));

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
            gpu_surface: None,
            telemetry: tel,
        });
        assert!(!app.viewer.has_active_remote_hw_cursor());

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
        assert!(app.viewer.has_active_remote_hw_cursor());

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

        // 4. Compact 640x420 & 1120x720 bounds check with live cursor overlay + audio mute icon.
        assert_labels_in_bounds(
            &mut app,
            640.,
            420.,
            1.,
            &["可控制", "仅查看", "声音", "文本输入", "快捷键"],
        );
        assert_labels_in_bounds(
            &mut app,
            1120.,
            720.,
            2.,
            &["可控制", "仅查看", "声音", "文本输入", "快捷键"],
        );

        // 5. Clicking "声音" immediately emits SetUspAudioMuted(muted: true) without restarting stream.
        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(1120., 720., 1.).unwrap();
        ctx.frame(&mut surface, &mut app);
        app.commands.clear();
        click_label(&mut ctx, &mut surface, &mut app, "声音");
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
    fn floating_ime_pill_hotkeys_relative_lock_and_stream_handoff() {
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
            ..StreamTelemetrySnapshot::default()
        };
        assert_eq!(relay_tel.transport_label(), "Relay");
        assert!(format_usp_telemetry_secondary(&relay_tel, true).contains("Relay"));
        assert!(format_usp_telemetry_detail(&relay_tel).contains("(Relay)"));
        assert!(format_usp_telemetry_detail(&relay_tel).contains(gpu_cas_label()));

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
            gpu_surface: None,
            telemetry: relay_tel,
        });

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(1120., 720., 1.).unwrap();
        ctx.frame(&mut surface, &mut app);

        // 1. IME pill starts closed, toggles open via "文本输入", pauses kb passthrough, submits, and closes on Esc.
        assert!(!app.viewer.ime_open);
        assert!(app.viewer.kb_passthrough_active);
        click_label(&mut ctx, &mut surface, &mut app, "文本输入");
        assert!(app.viewer.ime_open);
        assert!(!app.viewer.kb_passthrough_active);

        app.viewer.type_input = "你好 Unbezel".to_owned();
        ctx.frame(&mut surface, &mut app);
        app.commands.clear();
        click_label(&mut ctx, &mut surface, &mut app, "发送文本");
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::RemoteType { target: UiTarget::Peer(id), text }
                if id == "win-p3" && text == "你好 Unbezel"
        )));

        ctx.input.keys.push(Key::Escape);
        ctx.frame(&mut surface, &mut app);
        ctx.input.keys.clear();
        assert!(!app.viewer.ime_open);

        // 2. Hotkeys dropdown includes Windows Ctrl+Alt+Del and relative pointer lock.
        app.commands.clear();
        click_label(&mut ctx, &mut surface, &mut app, "快捷键");
        assert!(app.viewer.hotkeys_open);
        click_label(&mut ctx, &mut surface, &mut app, "相对指针锁定（3D / 游戏）");
        assert!(app.viewer.relative_pointer_lock);
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::SetRemoteWindowRelativeLock {
                target: Some(UiTarget::Peer(id)),
                locked: true,
            } if id == "win-p3"
        )));

        // 3. Seamless stream handoff preserves live session without emitting StopUspStream.
        let mut dst = RemoteViewerState::default();
        let handoff_cmds = app.viewer.handoff_stream_to(&mut dst);
        assert!(
            !handoff_cmds
                .iter()
                .any(|c| matches!(c, UiCommand::StopUspStream { .. })),
            "seamless handoff must not stop the live USP stream"
        );
        assert_eq!(dst.target, Some(peer));
        assert_eq!(dst.active_stream_session_id, Some(108));
        assert_eq!(dst.stream_status, UspStreamStatus::Streaming);
        assert!(dst.last_frame.is_some());
        assert_eq!(app.viewer.stream_status, UspStreamStatus::Idle);
        assert!(!app.viewer.relative_pointer_lock);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn standalone_phone_window_renders_nav_bar_and_right_click_emits_back() {
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};

        struct PhoneViewerApp {
            snap: AppSnapshot,
            viewer: RemoteViewerState,
            commands: Vec<UiCommand>,
        }
        impl cpui::App for PhoneViewerApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                render_viewer_window(ui, &self.snap, &mut self.viewer, &mut self.commands);
            }
        }

        let mut snap = AppSnapshot::default();
        let phone_dev = DeviceInfo::new(
            DeviceId::new("android-1"),
            "OnePlus 13",
            Platform::Android,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(1080, 2400, 6.7, 3.0),
            DeviceCapabilities::desktop_full(),
        );
        let mut peer = crate::state::test_hub_peer(phone_dev, "22".repeat(32), 350.0, 40.0, true);
        peer.rtt_ms = 1.4;
        peer.generation = 1;
        snap.connected_peers.push(peer);

        let peer = UiTarget::Peer("android-1".into());
        let mut app = PhoneViewerApp {
            snap,
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        let _ = app.viewer.select_target(peer.clone());
        let start = app.viewer.start_stream().unwrap();
        let request_id = match start {
            UiCommand::StartUspStream { request_id, .. } => request_id,
            other => panic!("expected StartUspStream, got {other:?}"),
        };
        app.viewer
            .on_usp_started(request_id, 91, &peer, UspStreamMode::HybridAdaptive);
        app.viewer.on_usp_frame(UspUiFrame {
            request_id,
            session_id: 91,
            target: peer,
            width: 180,
            height: 400,
            logical_width: 1080,
            logical_height: 2400,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::<[u8]>::from(vec![0x55; 180 * 400 * 4]),
            gpu_surface: None,
            telemetry: StreamTelemetrySnapshot {
                session_id: 91,
                fps: 60.0,
                bitrate_kbps: 2_800,
                rtt_us: 1_200,
                loss_pct: 0.0,
                fec_recovered: 0,
                idle_ratio: 0.1,
                mode_label: "混合自适应".into(),
                frame_prep_us: 90,
                quic_fallback: false,
                audio_active: false,
                audio_frames_rx: 0,
                audio_plc_frames: 0,
                relay_active: false,
                gpu_zero_copy: true,
                gpu_cas_active: false,
                ..StreamTelemetrySnapshot::default()
            },
        });

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface =
            cpui::Offscreen::new(PHONE_WINDOW_DEFAULT_W, PHONE_WINDOW_DEFAULT_H, 1.0).unwrap();
        for _ in 0..2 {
            ctx.frame(&mut surface, &mut app);
        }

        // Compact phone window auto-enables always_on_top and renders full bottom nav bar in bounds.
        assert!(app.viewer.always_on_top);
        let nodes = ctx.accessibility().nodes;
        for label in ["返回", "主页", "最近任务", "通知栏", "亮屏", "锁屏", "文本输入"] {
            let rect = nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("missing phone window nav button {label:?}"));
            assert!(
                rect.x0 >= 0.0
                    && rect.x1 <= f64::from(PHONE_WINDOW_DEFAULT_W)
                    && rect.y0 >= f64::from(PHONE_WINDOW_DEFAULT_H - PHONE_NAV_BAR_HEIGHT - 2.0)
                    && rect.y1 <= f64::from(PHONE_WINDOW_DEFAULT_H),
                "nav button {label:?} out of bottom bar bounds: {rect:?}"
            );
        }

        // Clicking 锁屏 emits RemoteUiAction(LockScreen).
        app.commands.clear();
        click_label(&mut ctx, &mut surface, &mut app, "锁屏");
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::RemoteUiAction {
                target: UiTarget::Peer(id),
                action: AgentUiAction::GlobalAction { action: DeviceGlobalAction::LockScreen },
                ..
            } if id == "android-1"
        )));

        // Right-clicking on the phone screen surface emits Android GlobalAction::Back (scrcpy-style).
        let img_rect = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("android-1 远端实时画面"))
            .and_then(|(_, n)| n.bounds())
            .expect("missing phone remote screen image");
        let cx = img_rect.x0.midpoint(img_rect.x1) as f32;
        let cy = img_rect.y0.midpoint(img_rect.y1) as f32;
        app.commands.clear();
        ctx.input.pointer = Some((cx, cy));
        ctx.input.secondary = true;
        ctx.frame(&mut surface, &mut app);
        ctx.input.secondary = false;
        assert!(
            app.commands.iter().any(|c| matches!(
                c,
                UiCommand::RemoteUiAction {
                    target: UiTarget::Peer(id),
                    action: AgentUiAction::GlobalAction { action: DeviceGlobalAction::Back },
                    ..
                } if id == "android-1"
            )),
            "right-click on phone surface must emit GlobalAction::Back, got: {:?}",
            app.commands
        );
        assert!(
            !app.commands.iter().any(|c| matches!(
                c,
                UiCommand::RemoteMouseButton {
                    button: MouseButton::Right,
                    ..
                }
            )),
            "right-click on phone surface should not send desktop right-click"
        );

        // Hovering over the phone surface MUST emit RemotePointerMove so the in-device Android
        // cursor smoothly tracks the pointer, and active drags must continue transmitting motion.
        // The right-click can also emit a warp. Model the next 60 Hz tick explicitly,
        // independent of how quickly the offscreen renderer completes the previous frame.
        app.viewer.last_pointer_warp_at = Instant::now().checked_sub(Duration::from_millis(16));
        app.commands.clear();
        ctx.input.pointer = Some((cx + 12.0, cy + 8.0));
        ctx.input.down = false;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.frame(&mut surface, &mut app);
        assert!(
            app.commands
                .iter()
                .any(|c| matches!(c, UiCommand::RemotePointerMove { .. })),
            "hover on phone viewport must emit RemotePointerMove so device cursor follows, got: {:?}",
            app.commands
        );

        // A fast tap whose press & release land in the SAME CPUI frame (`pressed=true,
        // released=true, down=false`) must emit BOTH Down and Up in order and never leave
        // `drag_left_down` stuck held down.
        app.commands.clear();
        ctx.input.pointer = Some((cx + 14.0, cy + 10.0));
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut surface, &mut app);
        ctx.input.pressed = false;
        ctx.input.released = false;
        assert!(
            !app.viewer.drag_left_down,
            "same-frame tap must not leave drag_left_down stuck"
        );
        let btn_states: Vec<ButtonState> = app
            .commands
            .iter()
            .filter_map(|c| match c {
                UiCommand::RemoteMouseButton {
                    button: MouseButton::Left,
                    state,
                    ..
                } => Some(*state),
                _ => None,
            })
            .collect();
        assert_eq!(
            btn_states,
            vec![ButtonState::Down, ButtonState::Up],
            "same-frame tap must emit ordered [Down, Up], got: {:?}",
            app.commands
        );

        app.commands.clear();
        ctx.input.pointer = Some((cx + 12.0, cy + 8.0));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut surface, &mut app);
        assert!(app.viewer.drag_left_down);

        app.commands.clear();
        ctx.input.pointer = Some((cx + 36.0, cy + 28.0));
        ctx.input.pressed = false;
        ctx.input.down = true;
        ctx.frame(&mut surface, &mut app);
        assert!(
            app.commands
                .iter()
                .any(|c| matches!(c, UiCommand::RemotePointerMove { .. })),
            "active drag on phone viewport must emit RemotePointerMove, got: {:?}",
            app.commands
        );
        ctx.input.down = false;
        ctx.input.released = true;
        ctx.frame(&mut surface, &mut app);
        assert!(!app.viewer.drag_left_down);
    }

    #[test]
    fn latency_hud_formats_stage_breakdown_and_slide_startup_cleanly() {
        let tel = StreamTelemetrySnapshot {
            session_id: 5,
            fps: 60.0,
            bitrate_kbps: 4800,
            rtt_us: 2_300,
            decode_us: 1_800,
            frame_prep_us: 400,
            frame_interval_us: 16_700,
            startup_offer_to_accept_ms: 48,
            startup_first_frame_ms: 92,
            codec_label: "H264".to_owned(),
            ..StreamTelemetrySnapshot::default()
        };
        let cold = format_usp_latency_hud(&tel, None);
        assert!(cold.contains("UDP"));
        assert!(cold.contains("解码"));
        assert!(cold.contains("准备"));
        assert!(cold.contains("间隔"));
        assert!(cold.contains("首帧 92ms"));

        let slide_cold = format_usp_latency_hud(&tel, Some((115, 240, false)));
        assert!(slide_cold.contains("滑启 240ms"));

        let slide_warm = format_usp_latency_hud(&tel, Some((115, 0, true)));
        assert!(slide_warm.contains("滑启 0ms(预热)"));
    }

    #[test]
    fn trace_status_helper_auto_expires_and_computes_countdown() {
        let now = ui_now_epoch_ms();
        let active = TraceStatus {
            active: true,
            started_ts_ms: now.saturating_sub(2_000),
            ends_ts_ms: now.saturating_add(12_500),
            remaining_ms: 12_500,
            sample_count: 10,
            capacity: 2400,
            ..TraceStatus::default()
        };
        assert!(trace_is_active(&active));
        assert!(trace_remaining_secs(&active) >= 12);

        let expired = TraceStatus {
            active: true,
            started_ts_ms: now.saturating_sub(20_000),
            ends_ts_ms: now.saturating_sub(5_000),
            remaining_ms: 0,
            sample_count: 21,
            capacity: 2400,
            ..TraceStatus::default()
        };
        assert!(
            !trace_is_active(&expired),
            "expired trace_status must not stay stuck active in UI"
        );
        assert_eq!(trace_remaining_secs(&expired), 0);

        let always_on_only = TraceStatus {
            active: false,
            always_on: true,
            sample_count: 512,
            anomaly_count: 2,
            ..TraceStatus::default()
        };
        assert!(
            !trace_is_active(&always_on_only),
            "always-on background ring must not mark manual 15s capture button as active"
        );
        assert_eq!(trace_remaining_secs(&always_on_only), 0);
    }

    #[test]
    fn telemetry_popover_shows_always_on_blackbox_and_emits_mark_and_manual_trace() {
        let snap = make_remote_peer_snapshot("win-trace", Platform::Windows, Vec::new());
        let mut app = RemoteControlTestApp {
            snap,
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        app.viewer.select_target(UiTarget::Peer("win-trace".into()));
        app.viewer.trace_status = TraceStatus {
            always_on: true,
            anomaly_count: 1,
            sample_count: 128,
            ..TraceStatus::default()
        };

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(960.0, 640.0, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);
        click_label(&mut ctx, &mut surface, &mut app, "连接中…");
        assert!(
            app.viewer.popover_open,
            "telemetry popover must open on click"
        );

        app.commands.clear();
        click_label(&mut ctx, &mut surface, &mut app, "标记卡顿 (1)");
        assert!(
            app.commands
                .iter()
                .any(|c| matches!(c, UiCommand::MarkLatencyAnomaly { reason: None })),
            "clicking 标记卡顿 must emit UiCommand::MarkLatencyAnomaly"
        );

        // Reopen if popover closed on click, then click 录 15s 追踪.
        if !app.viewer.popover_open {
            click_label(&mut ctx, &mut surface, &mut app, "连接中…");
        }
        app.commands.clear();
        click_label(&mut ctx, &mut surface, &mut app, "录 15s 追踪");
        assert!(
            app.commands
                .iter()
                .any(|c| matches!(c, UiCommand::StartLatencyTrace { duration_secs: 15 })),
            "clicking 录 15s 追踪 must still emit UiCommand::StartLatencyTrace"
        );
    }

    #[test]
    fn ime_open_pauses_keyboard_passthrough_without_clearing_remote_pointer_target() {
        let snap = make_remote_peer_snapshot("win-uipi", Platform::Windows, Vec::new());
        let mut app = RemoteControlTestApp {
            snap,
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        app.viewer.select_target(UiTarget::Peer("win-uipi".into()));
        let mut ctx = cpui::Context::new(Theme::light());
        let mut surface = cpui::Offscreen::new(960.0, 640.0, 1.0).unwrap();

        // 1. Focused live control enables keyboard passthrough on target.
        ctx.frame(&mut surface, &mut app);
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::SetRemoteWindowControl {
                target: Some(UiTarget::Peer(id)),
                keyboard_capture: true,
            } if id == "win-uipi"
        )));

        // 2. Opening IME pauses keyboard_capture while keeping target = Some("win-uipi") so no
        //    spurious FocusLeave races with subsequent clicks.
        app.commands.clear();
        app.viewer.ime_open = true;
        ctx.frame(&mut surface, &mut app);
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::SetRemoteWindowControl {
                target: Some(UiTarget::Peer(id)),
                keyboard_capture: false,
            } if id == "win-uipi"
        )));
        assert!(!app.commands.iter().any(|c| matches!(
            c,
            UiCommand::SetRemoteWindowControl { target: None, .. }
        )));
    }

    #[test]
    fn windows_uipi_probe_notice_surfaces_dismisses_and_reappears_on_new_blocks() {
        let mut viewer = RemoteViewerState::default();
        viewer.select_target(UiTarget::Peer("qianding".into()));

        // Helper not active, 0 blocks yet -> proactive warning notice.
        viewer.on_peer_elevated_input_status("qianding", true, false, false, 0);
        assert!(
            viewer
                .peer_uipi_warning
                .as_ref()
                .is_some_and(|(id, msg, count)| id == "qianding" && *count == 0 && msg.contains("管理员窗口控制"))
        );

        // User dismisses at count 0 -> stays dismissed until count grows.
        viewer.peer_uipi_dismissed = Some(("qianding".to_owned(), 0));
        viewer.on_peer_elevated_input_status("qianding", true, false, false, 0);
        assert_eq!(viewer.peer_uipi_dismissed, Some(("qianding".to_owned(), 0)));

        // New UIPI block arrives (count = 3) -> clears dismissal and surfaces exact block count.
        viewer.on_peer_elevated_input_status("qianding", true, false, false, 3);
        assert!(viewer.peer_uipi_dismissed.is_none());
        assert!(
            viewer
                .peer_uipi_warning
                .as_ref()
                .is_some_and(|(_, msg, count)| *count == 3 && msg.contains("3 次"))
        );

        // Enabling elevated helper clears warning immediately.
        viewer.on_peer_elevated_input_status("qianding", true, true, false, 3);
        assert!(viewer.peer_uipi_warning.is_none());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn viewer_supports_3way_handoff_buttons_transition_cards_adaptive_dpi_and_privacy_curtain() {
        use unbezel_proto::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec};

        let mut peer = crate::state::test_hub_peer(
            DeviceInfo::new(
                DeviceId::new("Office-Win"),
                "Office-Win",
                Platform::Windows,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
                DeviceCapabilities::desktop_full(),
            ),
            "cc".repeat(32),
            350.0,
            0.0,
            true,
        );
        peer.can_demote_to_physical = true;
        let snap = AppSnapshot {
            local_device: Some(DeviceInfo::new(
                DeviceId::new("MacBook"),
                "MacBook",
                Platform::MacOs,
                DeviceRole::Control,
                DisplaySpec::from_diagonal_inches(1728, 1117, 16.0, 2.0),
                DeviceCapabilities::desktop_full(),
            )),
            connected_peers: vec![peer],
            ..AppSnapshot::default()
        };

        let mut app = RemoteControlTestApp {
            snap,
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        app.viewer.target = Some(UiTarget::Peer("Office-Win".into()));
        app.viewer.transition_phase = RemoteTransitionPhase::ConnectingWorkspace;

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(980.0, 620.0, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);
        ctx.frame(&mut surface, &mut app);

        let all_texts = |ctx: &cpui::Context| -> Vec<String> {
            ctx.accessibility()
                .nodes
                .iter()
                .flat_map(|(_, n)| [n.label(), n.value()])
                .flatten()
                .map(str::to_owned)
                .collect()
        };

        // 1. ConnectingWorkspace transition renders verbatim copy + Esc×2 hint + 3-way toolbar buttons!
        let connecting = all_texts(&ctx);
        assert!(connecting.iter().any(|t| t == "正在接通工作区…"));
        assert!(connecting.iter().any(|t| t.contains("按 Esc × 2 取消")));
        assert!(connecting.iter().any(|t| t == "放回原屏"));
        assert!(connecting.iter().any(|t| t == "切为滑入"));

        // 2. WakingDisplay transition renders verbatim copy, and failure card shows 重试 / 返回本机.
        app.viewer.transition_phase = RemoteTransitionPhase::WakingDisplay;
        ctx.frame(&mut surface, &mut app);
        assert!(all_texts(&ctx).iter().any(|t| t == "正在唤醒远端屏幕…"));

        app.viewer.transition_phase = RemoteTransitionPhase::Failed {
            title: "未能唤醒屏幕".into(),
            detail: "未能唤醒屏幕，请在设备端亮屏后重试".into(),
        };
        ctx.frame(&mut surface, &mut app);
        let failed = all_texts(&ctx);
        assert!(failed.iter().any(|t| t == "未能唤醒屏幕，请在设备端亮屏后重试"));
        assert!(failed.iter().any(|t| t == "重试"));
        assert!(failed.iter().any(|t| t == "返回本机"));

        // 3. Click 「切为滑入」 sets pending_handoff_to_slide, 「放回原屏」 sets pending_demote_to_physical.
        app.viewer.transition_phase = RemoteTransitionPhase::None;
        ctx.frame(&mut surface, &mut app);
        let click_btn = |ctx: &mut cpui::Context, surface: &mut cpui::Offscreen, app: &mut RemoteControlTestApp, label: &str| {
            let r = ctx
                .accessibility()
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("missing viewer button {label:?}"));
            let pt = (r.x0.midpoint(r.x1) as f32, r.y0.midpoint(r.y1) as f32);
            for down in [false, true, false, false] {
                ctx.input.pointer = Some(pt);
                ctx.input.pressed = down && !ctx.input.down;
                ctx.input.released = !down && ctx.input.down;
                ctx.input.down = down;
                ctx.frame(surface, app);
            }
        };

        click_btn(&mut ctx, &mut surface, &mut app, "切为滑入");
        assert!(app.viewer.pending_handoff_to_slide);
        app.viewer.pending_handoff_to_slide = false;

        click_btn(&mut ctx, &mut surface, &mut app, "放回原屏");
        assert!(app.viewer.pending_demote_to_physical);
        app.viewer.pending_demote_to_physical = false;

        // 4. Open quality popover -> 「适配本屏尺寸」 is visible and emits SetRemoteDisplayProfile.
        click_btn(&mut ctx, &mut surface, &mut app, "画质");
        assert!(all_texts(&ctx).iter().any(|t| t == "适配本屏尺寸"));
        click_btn(&mut ctx, &mut surface, &mut app, "画质");

        // 5. Open hotkeys menu -> 「远控时开启隐私黑屏」 & 「断开远控后自动锁屏」 emit SetRemotePrivacyCurtain.
        app.commands.clear();
        click_btn(&mut ctx, &mut surface, &mut app, "快捷键");
        assert!(all_texts(&ctx).iter().any(|t| t == "远控时开启隐私黑屏"));
        assert!(all_texts(&ctx).iter().any(|t| t == "断开远控后自动锁屏"));
        click_btn(&mut ctx, &mut surface, &mut app, "远控时开启隐私黑屏");
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::SetRemotePrivacyCurtain {
                device_id,
                config: unbezel_proto::PrivacyCurtainConfig {
                    mask_display: true,
                    ..
                },
            } if device_id == "Office-Win"
        )));
    }

    #[test]
    fn adaptive_display_profile_uses_logical_pixels_and_auto_applies_remembered_peer_on_stream_ready()
    {
        // 1. Logical pixel calculation never multiplies viewport dimensions by HiDPI scale factor.
        assert_eq!(
            resolve_adaptive_profile_logical_request(1440.0, 900.0, 2.0),
            (1440, 900, 2.0)
        );
        assert_eq!(
            resolve_adaptive_profile_logical_request(1920.0, 1080.0, 1.5),
            (1920, 1080, 1.5)
        );
        assert_eq!(
            resolve_adaptive_profile_logical_request(500.0, 320.0, 2.0),
            (640, 480, 2.0)
        );

        // 2. Remembered `adaptive_resolution_peers` emits `SetRemoteDisplayProfile` once USP
        //    stream becomes ready (`Streaming` + `session_id`), with logical viewport pixels,
        //    and does not duplicate on subsequent frames.
        let mut snap = make_remote_peer_snapshot("Studio-Win", Platform::Windows, Vec::new());
        snap.adaptive_resolution_peers = vec!["Studio-Win".to_owned()];

        let mut app = RemoteControlTestApp {
            snap,
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        let target = UiTarget::Peer("Studio-Win".into());
        let _ = app.viewer.select_target(target.clone());
        let mut ctx = cpui::Context::new(Theme::light());
        let mut surface = cpui::Offscreen::new(1440.0, 900.0, 2.0).unwrap();

        // Frame 1: auto-starts stream (`Starting`), toggle synced ON, no profile emit yet.
        ctx.frame(&mut surface, &mut app);
        assert!(app.viewer.adaptive_resolution_enabled);
        let req_id = app.viewer.active_stream_request_id;
        assert!(
            !app.commands
                .iter()
                .any(|c| matches!(c, UiCommand::SetRemoteDisplayProfile { .. }))
        );

        // Stream starts -> next frame emits logical 1440x900 SetRemoteDisplayProfile exactly once!
        app.commands.clear();
        app.viewer
            .on_usp_started(req_id, 55, &target, UspStreamMode::HybridAdaptive);
        ctx.frame(&mut surface, &mut app);
        let profile_cmds: Vec<_> = app
            .commands
            .iter()
            .filter(|c| matches!(c, UiCommand::SetRemoteDisplayProfile { .. }))
            .collect();
        assert_eq!(profile_cmds.len(), 1);
        assert!(matches!(
            profile_cmds[0],
            UiCommand::SetRemoteDisplayProfile {
                device_id,
                display_index: 0,
                width: 1440,
                height: 900,
                scale_factor,
                restore: false,
            } if device_id == "Studio-Win" && (*scale_factor - 1.0).abs() < 0.01
        ));

        // Subsequent frame for same session must not spam duplicate requests.
        app.commands.clear();
        ctx.frame(&mut surface, &mut app);
        assert!(
            !app.commands
                .iter()
                .any(|c| matches!(c, UiCommand::SetRemoteDisplayProfile { .. }))
        );
    }

    #[test]
    fn viewer_does_not_auto_start_stream_while_connecting_dormant_wan_peer() {
        let mut snap = make_remote_peer_snapshot("Office-Mac", Platform::MacOs, Vec::new());
        snap.connected_peers[0].connected = false;
        snap.connected_peers[0].reachable = true;

        let mut app = RemoteControlTestApp {
            snap,
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        let _ = app.viewer.select_target(UiTarget::Peer("Office-Mac".into()));
        app.viewer.transition_phase = RemoteTransitionPhase::ConnectingWorkspace;

        let mut ctx = cpui::Context::new(Theme::light());
        let mut surface = cpui::Offscreen::new(1120.0, 720.0, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);
        assert!(
            !app.commands
                .iter()
                .any(|c| matches!(c, UiCommand::StartUspStream { .. })),
            "dormant/connecting peer must wait for WAN connect before starting USP stream"
        );
    }

    #[test]
    fn windows_error_status_card_offers_ctrl_alt_del_hotkey_for_lock_screen_recovery() {
        let snap = make_remote_peer_snapshot("Studio-Win", Platform::Windows, Vec::new());
        let mut app = RemoteControlTestApp {
            snap,
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        let _ = app.viewer.select_target(UiTarget::Peer("Studio-Win".into()));
        app.viewer.auto_stream_pending = false;
        app.viewer.control_enabled = true;
        app.viewer.last_error = Some(
            "远端 Windows 正处于锁屏/登录安全桌面（Winlogon），请在远端「系统权限」安装或更新系统服务后重试"
                .to_owned(),
        );

        let mut ctx = cpui::Context::new(Theme::light());
        let mut surface = cpui::Offscreen::new(1120.0, 720.0, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);
        app.commands.clear();

        click_label(&mut ctx, &mut surface, &mut app, "Ctrl+Alt+Del");
        assert!(app.commands.iter().any(|c| matches!(
            c,
            UiCommand::RemoteHotkey {
                target: UiTarget::Peer(id),
                modifiers,
                key: KeyCode::Delete,
            } if id == "Studio-Win"
                && modifiers.as_slice() == [KeyCode::ControlLeft, KeyCode::AltLeft]
        )));

        assert!(!app.viewer.pending_return_to_local);
        click_label(&mut ctx, &mut surface, &mut app, "返回本机");
        assert!(
            app.viewer.pending_return_to_local,
            "error status card outline '返回本机' button must trigger return to local"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn viewer_pre_scaled_frame_preserves_source_resolution_aspect_cursor_pointer_and_1to1_cpui_size()
     {
        let snap = make_remote_peer_snapshot("Win4K", Platform::Windows, Vec::new());
        let mut app = RemoteControlTestApp {
            snap,
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        let target = UiTarget::Peer("Win4K".into());
        let _ = app.viewer.select_target(target.clone());
        let start = app.viewer.start_stream().unwrap();
        let req_id = match start {
            UiCommand::StartUspStream { request_id, .. } => request_id,
            other => panic!("expected StartUspStream, got {other:?}"),
        };
        app.viewer
            .on_usp_started(req_id, 501, &target, UspStreamMode::HybridAdaptive);

        // Compute the exact physical draw size CPUI will blit inside a 1120x720 @ 1.5x HiDPI window.
        let win_w = 1120.0f32;
        let win_h = 720.0f32;
        let scale = 1.5f32;
        let stage_w = win_w;
        let stage_h = win_h - VIEWER_HEADER_HEIGHT - 1.0;
        let pad = 12.0f32;
        let (draw_w, draw_h) = compute_fitted_surface_size(
            3840,
            2160,
            stage_w - pad * 2.0,
            stage_h - pad * 2.0,
            scale,
        );
        let (target_px_w, target_px_h) =
            compute_viewer_target_physical_size(draw_w, draw_h, None, scale).unwrap();
        assert!(
            target_px_w < 3840 && target_px_h < 2160,
            "window physical draw size {target_px_w}x{target_px_h} should be smaller than 4K source"
        );

        // Deliver a pre-scaled RGBA buffer sized 1:1 to physical draw pixels while source stays 4K.
        let rgba_arc: Arc<[u8]> = Arc::from(vec![0x42u8; (target_px_w * target_px_h * 4) as usize]);
        let rgba_ptr = rgba_arc.as_ptr();
        let tel = StreamTelemetrySnapshot {
            session_id: 501,
            fps: 60.0,
            bitrate_kbps: 14_000,
            rtt_us: 900,
            mode_label: "混合自适应".into(),
            presented_width: target_px_w,
            presented_height: target_px_h,
            ..StreamTelemetrySnapshot::default()
        };
        app.viewer.on_usp_frame(UspUiFrame {
            request_id: req_id,
            session_id: 501,
            target: target.clone(),
            width: 3840,
            height: 2160,
            logical_width: 1920,
            logical_height: 1080,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: rgba_arc,
            gpu_surface: None,
            telemetry: tel,
        });

        let stored = app
            .viewer
            .last_frame
            .as_ref()
            .expect("stored frame")
            .clone();
        assert_eq!(
            (stored.width, stored.height),
            (3840, 2160),
            "source resolution must stay 3840x2160"
        );
        let bmp = stored.bitmap_if_ready().expect("pre-scaled bitmap ready");
        assert_eq!(bmp.size(), (target_px_w, target_px_h));
        assert_eq!(
            bmp.rgba().as_ptr(),
            rgba_ptr,
            "pre-scaled RGBA must hand off zero-copy into cpui::Bitmap"
        );

        // Remote hardware cursor at source center (1920, 1080) maps to exact center of draw surface.
        app.viewer.on_usp_cursor(UspUiCursor {
            request_id: req_id,
            session_id: 501,
            target: target.clone(),
            x: 1920,
            y: 1080,
            visible: true,
            shape_id: 77,
            shape: Some(crate::backend::UspUiCursorShape {
                width: 16,
                height: 16,
                hotspot_x: 0,
                hotspot_y: 0,
                rgba: Arc::from(vec![0xFFu8; 16 * 16 * 4]),
            }),
        });
        let (_, cx, cy, _, _) =
            compute_remote_cursor_draw(&app.viewer, &stored, draw_w, draw_h).expect("cursor draw");
        assert!(
            (cx - draw_w * 0.5).abs() < 1.0 && (cy - draw_h * 0.5).abs() < 1.0,
            "cursor at 4K source center must map to draw center ({}, {}), got ({cx}, {cy})",
            draw_w * 0.5,
            draw_h * 0.5
        );

        // Render on a real 1.5x HiDPI cpui::Offscreen surface and verify exact physical target size
        // reporting, 4K HUD telemetry text, and accurate mouse pointer mapping!
        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(win_w, win_h, scale).unwrap();
        for _ in 0..3 {
            ctx.frame(&mut surface, &mut app);
        }

        let reported = app
            .viewer
            .reported_viewer_target_px
            .expect("viewer must report physical target px when not using native GPU layer");
        let img_bounds = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("Win4K 远端实时画面"))
            .and_then(|(_, n)| n.bounds())
            .expect("remote frame image bounds");
        let actual_cpui_w = (cpui_round_half_up(img_bounds.x1 as f32 * scale)
            - cpui_round_half_up(img_bounds.x0 as f32 * scale))
        .max(0.0) as u32;
        let actual_cpui_h = (cpui_round_half_up(img_bounds.y1 as f32 * scale)
            - cpui_round_half_up(img_bounds.y0 as f32 * scale))
        .max(0.0) as u32;
        assert_eq!(
            reported,
            (actual_cpui_w, actual_cpui_h),
            "reported target px must match cpui drawn_size 1:1 to bypass scale_rgba"
        );

        // Clicking exact center of the rendered frame maps to remote logical center (~959.5, ~539.5).
        app.commands.clear();
        let mid_x = img_bounds.x0.midpoint(img_bounds.x1) as f32;
        let mid_y = img_bounds.y0.midpoint(img_bounds.y1) as f32;
        ctx.input.pointer = Some((mid_x, mid_y));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut surface, &mut app);
        ctx.input.pressed = false;
        ctx.input.down = false;
        let click_pos = app.commands.iter().find_map(|c| match c {
            UiCommand::RemoteMouseButton { x_px, y_px, .. } => Some((*x_px, *y_px)),
            _ => None,
        });
        let (rx, ry) = click_pos.expect("mouse click mapped to remote logical coordinates");
        assert!(
            (rx - 959.5).abs() <= 2.0 && (ry - 539.5).abs() <= 2.0,
            "pointer click at center must map to remote 1920x1080 center, got ({rx}, {ry})"
        );

        // Quality popover HUD still reports native source 3840x2160 · 2.0x (not scaled bitmap dims).
        let pill_label =
            format_usp_telemetry_compact(app.viewer.stream_telemetry.as_ref().expect("telemetry"));
        click_label(&mut ctx, &mut surface, &mut app, &pill_label);
        assert!(
            ctx.accessibility()
                .nodes
                .iter()
                .filter_map(|(_, n)| n.label().or_else(|| n.value()))
                .any(|t| t.contains("3840×2160 · 2.0×")),
            "HUD must preserve native 3840×2160 · 2.0× source telemetry"
        );

        // Resizing the viewer window updates reported_viewer_target_px to the new exact physical size.
        let mut resized_surface = cpui::Offscreen::new(800.0, 520.0, 1.0).unwrap();
        for _ in 0..2 {
            ctx.frame(&mut resized_surface, &mut app);
        }
        let resized_target = app
            .viewer
            .reported_viewer_target_px
            .expect("resized target px");
        assert!(
            resized_target.0 < reported.0 && resized_target.1 < reported.1,
            "shrinking viewer window must lower reported physical target from {reported:?}, got {resized_target:?}"
        );

        // Stopping stream clears reported target size cleanly.
        let _ = app.viewer.stop_stream();
        assert_eq!(app.viewer.reported_viewer_target_px, None);
    }

    #[test]
    fn decoded_remote_frame_lazy_gpu_surface_resolve_scales_and_preserves_source_dims() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use unbezel_runtime::{HwResult, NativeSurfaceHandle, PixelFormat};

        #[derive(Debug)]
        struct TestGpuSurface {
            w: u32,
            h: u32,
            hw_scale: bool,
            scaled_hits: AtomicUsize,
        }
        impl FrameSurface for TestGpuSurface {
            fn width(&self) -> u32 {
                self.w
            }
            fn height(&self) -> u32 {
                self.h
            }
            fn pixel_format(&self) -> PixelFormat {
                PixelFormat::Bgra8
            }
            fn native_handle(&self) -> NativeSurfaceHandle {
                NativeSurfaceHandle::CpuBuffer
            }
            fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
                for px in dst.as_chunks_mut::<4>().0 {
                    *px = [0x80, 0x40, 0x10, 0xFF];
                }
                Ok(())
            }
            fn read_rgba_scaled_into(
                &self,
                dst_w: u32,
                dst_h: u32,
                dst: &mut [u8],
            ) -> HwResult<bool> {
                self.scaled_hits.fetch_add(1, Ordering::Relaxed);
                if !self.hw_scale {
                    return Ok(false);
                }
                let len = (dst_w as usize) * (dst_h as usize) * 4;
                for px in dst[..len].as_chunks_mut::<4>().0 {
                    *px = [0x12, 0x34, 0x56, 0x00];
                }
                Ok(true)
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        // 1. Hardware scaled path on GPU surface.
        let surf_hw = Arc::new(TestGpuSurface {
            w: 1080,
            h: 2400,
            hw_scale: true,
            scaled_hits: AtomicUsize::new(0),
        });
        let frame_hw = DecodedRemoteFrame::from_gpu_surface(
            UiTarget::Peer("phone".into()),
            surf_hw.clone(),
            1080,
            2400,
            360,
            800,
            0,
            0.0,
            0.0,
            1080 * 2400 * 4,
            Instant::now(),
        );
        let bmp_hw = frame_hw
            .resolve_bitmap_for_target(Some((270, 600)))
            .expect("hw scaled bitmap");
        assert_eq!((frame_hw.width, frame_hw.height), (1080, 2400));
        assert_eq!(bmp_hw.size(), (270, 600));
        assert_eq!(&bmp_hw.rgba()[..4], &[0x12, 0x34, 0x56, 0xFF]);
        assert_eq!(surf_hw.scaled_hits.load(Ordering::Relaxed), 1);

        // 2. Fallback CPU fast-scale path on GPU surface when read_rgba_scaled_into returns Ok(false).
        let surf_sw = Arc::new(TestGpuSurface {
            w: 240,
            h: 480,
            hw_scale: false,
            scaled_hits: AtomicUsize::new(0),
        });
        let frame_sw = DecodedRemoteFrame::from_gpu_surface(
            UiTarget::Peer("phone".into()),
            surf_sw.clone(),
            240,
            480,
            240,
            480,
            0,
            0.0,
            0.0,
            240 * 480 * 4,
            Instant::now(),
        );
        let bmp_sw = frame_sw
            .resolve_bitmap_for_target(Some((120, 240)))
            .expect("cpu fallback scaled bitmap");
        assert_eq!((frame_sw.width, frame_sw.height), (240, 480));
        assert_eq!(bmp_sw.size(), (120, 240));
        assert_eq!(&bmp_sw.rgba()[..4], &[0x10, 0x40, 0x80, 0xFF]);
        assert_eq!(surf_sw.scaled_hits.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn viewer_presentation_requests_cpu_scaled_for_portrait_card_and_unavailable_or_failed_gpu_layer()
     {
        use unbezel_runtime::CpuFrameSurface;

        struct StageTestApp {
            snap: AppSnapshot,
            viewer: RemoteViewerState,
            allow_native_gpu_layer: bool,
            commands: Vec<UiCommand>,
            observed_wants_gpu: bool,
            observed_can_use_gpu: bool,
        }
        impl cpui::App for StageTestApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let (stage_w, stage_h) = ui.window_size();
                let stage_rect = Rect::new(0.0, 0.0, stage_w, stage_h);
                if let Some(ref f) = self.viewer.last_frame {
                    self.observed_wants_gpu = self.viewer.wants_native_gpu_layer(
                        ui,
                        self.allow_native_gpu_layer,
                        f.width,
                        f.height,
                        stage_w,
                        stage_h,
                    );
                    self.observed_can_use_gpu = self.viewer.can_use_native_gpu_layer(
                        ui,
                        self.allow_native_gpu_layer,
                        stage_w,
                        stage_h,
                    );
                }
                render_remote_frame_stage(
                    ui,
                    &self.snap,
                    &mut self.viewer,
                    stage_rect,
                    stage_w,
                    stage_h,
                    12.0,
                    false,
                    self.allow_native_gpu_layer,
                    false,
                    &mut self.commands,
                );
            }
        }

        let _exclusive = lock_global_viewer_presentation_for_test();

        let target = UiTarget::Peer("PhoneOrDesktop".into());
        let snap = make_remote_peer_snapshot("PhoneOrDesktop", Platform::MacOs, Vec::new());
        let mut app = StageTestApp {
            snap,
            viewer: RemoteViewerState::default(),
            allow_native_gpu_layer: true,
            commands: Vec::new(),
            observed_wants_gpu: true,
            observed_can_use_gpu: true,
        };
        let _ = app.viewer.select_target(target.clone());
        let UiCommand::StartUspStream { request_id, .. } = app.viewer.start_stream().unwrap()
        else {
            panic!("expected StartUspStream");
        };
        app.viewer
            .on_usp_started(request_id, 601, &target, UspStreamMode::HybridAdaptive);

        // 1. Portrait phone frame (1080x2400) on landscape host (1280x800@2x) must NEVER request
        //    native GPU layer, and must publish explicit `CpuScaled` with portrait physical dims.
        let portrait_surf: Arc<dyn FrameSurface> = Arc::new(
            CpuFrameSurface::from_bgra(1080, 2400, vec![0x33u8; 1080 * 2400 * 4]).unwrap(),
        );
        app.viewer.on_usp_frame(UspUiFrame {
            request_id,
            session_id: 601,
            target: target.clone(),
            width: 1080,
            height: 2400,
            logical_width: 360,
            logical_height: 800,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::from([]),
            gpu_surface: Some(portrait_surf),
            telemetry: StreamTelemetrySnapshot {
                session_id: 601,
                fps: 60.0,
                ..StreamTelemetrySnapshot::default()
            },
        });

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(1280.0, 800.0, 2.0).unwrap();
        for _ in 0..2 {
            ctx.frame(&mut surface, &mut app);
        }
        assert!(
            !app.observed_wants_gpu && !app.observed_can_use_gpu,
            "portrait phone card must disable native GPU layer"
        );
        match app.viewer.reported_viewer_presentation {
            Some(UspViewerPresentation::CpuScaled { width, height }) => {
                assert!(
                    width < height && width > 0 && height > 0,
                    "portrait card must publish portrait CpuScaled target, got {width}x{height}"
                );
                assert_eq!(
                    unbezel_runtime::usp_viewer_presentation(),
                    Some(UspViewerPresentation::CpuScaled { width, height })
                );
            }
            other => panic!("expected CpuScaled for portrait phone card, got {other:?}"),
        }

        // 2. Landscape desktop frame with unavailable native window handle (Offscreen surface ->
        //    no AppKit layer) OR failed native layer (`mac_gpu_layer_failed = true`) must also
        //    publish explicit `CpuScaled` so receiver worker scales off the UI thread.
        let desktop_surf: Arc<dyn FrameSurface> = Arc::new(
            CpuFrameSurface::from_bgra(1920, 1080, vec![0x55u8; 1920 * 1080 * 4]).unwrap(),
        );
        app.viewer.on_usp_frame(UspUiFrame {
            request_id,
            session_id: 601,
            target: target.clone(),
            width: 1920,
            height: 1080,
            logical_width: 1920,
            logical_height: 1080,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::from([]),
            gpu_surface: Some(desktop_surf),
            telemetry: StreamTelemetrySnapshot {
                session_id: 601,
                fps: 60.0,
                ..StreamTelemetrySnapshot::default()
            },
        });
        for _ in 0..2 {
            ctx.frame(&mut surface, &mut app);
        }
        assert!(
            !app.observed_wants_gpu && !app.observed_can_use_gpu,
            "unavailable native layer handle must fall back to explicit CpuScaled"
        );
        match app.viewer.reported_viewer_presentation {
            Some(UspViewerPresentation::CpuScaled { width, height }) => {
                assert!(
                    width > height,
                    "landscape stage must publish landscape CpuScaled target, got {width}x{height}"
                );
                assert_eq!(
                    unbezel_runtime::usp_viewer_presentation(),
                    Some(UspViewerPresentation::CpuScaled { width, height })
                );
            }
            other => panic!("expected CpuScaled when native layer unavailable, got {other:?}"),
        }

        // 3. `native_gpu_layer_failed` disables native layer and resets cleanly on new stream/clear.
        app.viewer.native_gpu_layer_failed = true;
        ctx.frame(&mut surface, &mut app);
        assert!(!app.observed_wants_gpu && !app.observed_can_use_gpu);
        let _ = app.viewer.start_stream();
        assert!(!app.viewer.native_gpu_layer_failed);
        app.viewer.native_gpu_layer_failed = true;
        app.viewer.clear_frame_state();
        assert!(!app.viewer.native_gpu_layer_failed);
        let _ = app.viewer.stop_stream();
        assert_eq!(unbezel_runtime::usp_viewer_presentation(), None);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn rapid_stop_start_preserves_session_b_runtime_presentation_after_delayed_stop_from_session_a()
    {
        let _exclusive = lock_global_viewer_presentation_for_test();

        let peer = UiTarget::Peer("win-rapid".into());
        let snap = make_remote_peer_snapshot("win-rapid", Platform::Windows, Vec::new());
        let mut app = RemoteControlTestApp {
            snap: snap.clone(),
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        let _ = app.viewer.select_target(peer.clone());

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface_a = cpui::Offscreen::new(960.0, 600.0, 1.0).unwrap();

        // Session A starts and renders a live frame, publishing its presentation target.
        let UiCommand::StartUspStream {
            request_id: req_a, ..
        } = app.viewer.start_stream().unwrap()
        else {
            panic!("expected StartUspStream A");
        };
        app.viewer
            .on_usp_started(req_a, 10, &peer, UspStreamMode::HybridAdaptive);
        app.viewer.on_usp_frame(UspUiFrame {
            request_id: req_a,
            session_id: 10,
            target: peer.clone(),
            width: 1920,
            height: 1080,
            logical_width: 1920,
            logical_height: 1080,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::from(vec![0x11u8; 1920 * 1080 * 4]),
            gpu_surface: None,
            telemetry: StreamTelemetrySnapshot {
                session_id: 10,
                fps: 60.0,
                ..StreamTelemetrySnapshot::default()
            },
        });
        for _ in 0..2 {
            ctx.frame(&mut surface_a, &mut app);
        }
        assert!(app.viewer.reported_viewer_presentation.is_some());

        // Rapidly stop session A and immediately start session B at a different window size.
        let _ = app.viewer.stop_stream();
        let UiCommand::StartUspStream {
            request_id: req_b, ..
        } = app.viewer.start_stream().unwrap()
        else {
            panic!("expected StartUspStream B");
        };
        assert_ne!(req_a, req_b);
        app.viewer
            .on_usp_started(req_b, 11, &peer, UspStreamMode::HybridAdaptive);
        app.viewer.on_usp_frame(UspUiFrame {
            request_id: req_b,
            session_id: 11,
            target: peer.clone(),
            width: 3840,
            height: 2160,
            logical_width: 1920,
            logical_height: 1080,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::from(vec![0x22u8; 640 * 360 * 4]),
            gpu_surface: None,
            telemetry: StreamTelemetrySnapshot {
                session_id: 11,
                fps: 60.0,
                presented_width: 640,
                presented_height: 360,
                ..StreamTelemetrySnapshot::default()
            },
        });
        let mut surface_b = cpui::Offscreen::new(1120.0, 720.0, 1.5).unwrap();
        for _ in 0..2 {
            ctx.frame(&mut surface_b, &mut app);
        }
        let pres_b = app
            .viewer
            .reported_viewer_presentation
            .expect("session B presentation must be published");
        let target_b = app
            .viewer
            .reported_viewer_target_px
            .expect("session B target px must be published");
        assert_eq!(unbezel_runtime::usp_viewer_presentation(), Some(pres_b));

        // Delayed stale `on_usp_stopped` from session A arrives while session B is active:
        // session B's viewer cache AND process-wide runtime target MUST remain completely intact!
        app.viewer.on_usp_stopped(
            req_a,
            Some(10),
            &peer,
            Some("delayed stop from session A".to_owned()),
            true,
        );
        assert_eq!(app.viewer.stream_status, UspStreamStatus::Streaming);
        assert_eq!(app.viewer.active_stream_session_id, Some(11));
        assert_eq!(app.viewer.reported_viewer_presentation, Some(pres_b));
        assert_eq!(app.viewer.reported_viewer_target_px, Some(target_b));
        assert_eq!(
            unbezel_runtime::usp_viewer_presentation(),
            Some(pres_b),
            "delayed stop from session A must NOT wipe session B's runtime target"
        );

        // Even if a second stale viewer instance owning an older token stops/clears now,
        // session B's active runtime presentation must remain untouched.
        let mut stale_viewer = RemoteViewerState::default();
        let _ = stale_viewer.select_target(peer.clone());
        let _ = stale_viewer.start_stream();
        let _ = stale_viewer.stop_stream();
        assert_eq!(
            unbezel_runtime::usp_viewer_presentation(),
            Some(pres_b),
            "clearing a non-owning viewer must NOT wipe session B's runtime target"
        );

        // Stopping session B itself clears cleanly.
        let _ = app.viewer.stop_stream();
        assert_eq!(app.viewer.reported_viewer_presentation, None);
        assert_eq!(unbezel_runtime::usp_viewer_presentation(), None);
        let _ = snap;
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn ui_fallback_never_reads_gpu_surface_on_ui_thread_and_thumbnail_worker_offloads_readback() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread::ThreadId;
        use unbezel_runtime::{HwResult, NativeSurfaceHandle, PixelFormat};

        #[derive(Debug)]
        struct NoUiReadbackSurface {
            w: u32,
            h: u32,
            ui_thread: ThreadId,
            ui_readbacks: AtomicUsize,
            bg_readbacks: AtomicUsize,
        }
        impl NoUiReadbackSurface {
            fn record_readback(&self) {
                if std::thread::current().id() == self.ui_thread {
                    self.ui_readbacks.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.bg_readbacks.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        impl FrameSurface for NoUiReadbackSurface {
            fn width(&self) -> u32 {
                self.w
            }
            fn height(&self) -> u32 {
                self.h
            }
            fn pixel_format(&self) -> PixelFormat {
                PixelFormat::Bgra8
            }
            fn native_handle(&self) -> NativeSurfaceHandle {
                NativeSurfaceHandle::CpuBuffer
            }
            fn read_bgra_into(&self, dst: &mut [u8]) -> HwResult<()> {
                self.record_readback();
                for px in dst.as_chunks_mut::<4>().0 {
                    *px = [0x90, 0x50, 0x20, 0xFF];
                }
                Ok(())
            }
            fn read_rgba_scaled_into(
                &self,
                dst_w: u32,
                dst_h: u32,
                dst: &mut [u8],
            ) -> HwResult<bool> {
                self.record_readback();
                let len = (dst_w as usize) * (dst_h as usize) * 4;
                for px in dst[..len].as_chunks_mut::<4>().0 {
                    *px = [0x22, 0x44, 0x88, 0x00];
                }
                Ok(true)
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        struct FallbackStageApp {
            snap: AppSnapshot,
            viewer: RemoteViewerState,
            allow_native_gpu_layer: bool,
            commands: Vec<UiCommand>,
        }
        impl cpui::App for FallbackStageApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let (w, h) = ui.window_size();
                render_remote_frame_stage(
                    ui,
                    &self.snap,
                    &mut self.viewer,
                    Rect::new(0.0, 0.0, w, h),
                    w,
                    h,
                    12.0,
                    false,
                    self.allow_native_gpu_layer,
                    false,
                    &mut self.commands,
                );
            }
        }

        let _exclusive = lock_global_viewer_presentation_for_test();
        let ui_thread = std::thread::current().id();
        let target = UiTarget::Peer("Mac4K".into());
        let snap = make_remote_peer_snapshot("Mac4K", Platform::MacOs, Vec::new());

        let mut app = FallbackStageApp {
            snap,
            viewer: RemoteViewerState::default(),
            allow_native_gpu_layer: true,
            commands: Vec::new(),
        };
        let _ = app.viewer.select_target(target.clone());
        let UiCommand::StartUspStream { request_id, .. } = app.viewer.start_stream().unwrap()
        else {
            panic!("expected StartUspStream");
        };
        app.viewer
            .on_usp_started(request_id, 701, &target, UspStreamMode::HybridAdaptive);

        // Seed a prior CPU bitmap so fallback retains a valid displayable image during the 1-frame
        // background switch without ever invoking synchronous GPU readback on the UI thread.
        app.viewer.on_usp_frame(UspUiFrame {
            request_id,
            session_id: 701,
            target: target.clone(),
            width: 3840,
            height: 2160,
            logical_width: 1920,
            logical_height: 1080,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::from(vec![0x33u8; 320 * 180 * 4]),
            gpu_surface: None,
            telemetry: StreamTelemetrySnapshot {
                session_id: 701,
                fps: 60.0,
                presented_width: 320,
                presented_height: 180,
                ..StreamTelemetrySnapshot::default()
            },
        });
        assert!(app.viewer.last_cpu_bitmap.is_some());

        // Deliver a 4K GPU-only frame whose `FrameSurface` records any UI-thread readback.
        let gpu_4k = Arc::new(NoUiReadbackSurface {
            w: 3840,
            h: 2160,
            ui_thread,
            ui_readbacks: AtomicUsize::new(0),
            bg_readbacks: AtomicUsize::new(0),
        });
        app.viewer.on_usp_frame(UspUiFrame {
            request_id,
            session_id: 701,
            target: target.clone(),
            width: 3840,
            height: 2160,
            logical_width: 1920,
            logical_height: 1080,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::from([]),
            gpu_surface: Some(gpu_4k.clone()),
            telemetry: StreamTelemetrySnapshot {
                session_id: 701,
                fps: 60.0,
                gpu_zero_copy: true,
                ..StreamTelemetrySnapshot::default()
            },
        });

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(1280.0, 800.0, 2.0).unwrap();

        // 1. Native layer unavailable / failed (`native_gpu_layer_failed = true`) fallback:
        app.viewer.native_gpu_layer_failed = true;
        ctx.frame(&mut surface, &mut app);
        assert_eq!(
            gpu_4k.ui_readbacks.load(Ordering::Relaxed),
            0,
            "native layer failure fallback must NOT read GPU surface synchronously on UI thread"
        );
        assert!(matches!(
            unbezel_runtime::usp_viewer_presentation(),
            Some(UspViewerPresentation::CpuScaled { .. })
        ));

        // 2. Slide animation (`allow_native_gpu_layer = false`) fallback:
        app.viewer.native_gpu_layer_failed = false;
        app.allow_native_gpu_layer = false;
        ctx.frame(&mut surface, &mut app);
        assert_eq!(
            gpu_4k.ui_readbacks.load(Ordering::Relaxed),
            0,
            "slide animation fallback must NOT read GPU surface synchronously on UI thread"
        );
        assert!(matches!(
            unbezel_runtime::usp_viewer_presentation(),
            Some(UspViewerPresentation::CpuScaled { .. })
        ));

        // 3. Portrait phone card fallback with GPU-only surface:
        let gpu_portrait = Arc::new(NoUiReadbackSurface {
            w: 1080,
            h: 2400,
            ui_thread,
            ui_readbacks: AtomicUsize::new(0),
            bg_readbacks: AtomicUsize::new(0),
        });
        app.allow_native_gpu_layer = true;
        app.viewer.on_usp_frame(UspUiFrame {
            request_id,
            session_id: 701,
            target,
            width: 1080,
            height: 2400,
            logical_width: 360,
            logical_height: 800,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::from([]),
            gpu_surface: Some(gpu_portrait.clone()),
            telemetry: StreamTelemetrySnapshot {
                session_id: 701,
                fps: 60.0,
                gpu_zero_copy: true,
                ..StreamTelemetrySnapshot::default()
            },
        });
        ctx.frame(&mut surface, &mut app);
        assert_eq!(
            gpu_portrait.ui_readbacks.load(Ordering::Relaxed),
            0,
            "portrait phone card fallback must NOT read GPU surface synchronously on UI thread"
        );
        assert!(matches!(
            unbezel_runtime::usp_viewer_presentation(),
            Some(UspViewerPresentation::CpuScaled { width, height }) if width < height
        ));

        // 4. Switcher thumbnail worker offloads 4K GPU-surface thumbnail capture onto background
        //    thread with zero UI-thread readbacks.
        let mut thumb_worker = SwitcherThumbnailWorker::new();
        assert!(thumb_worker.submit_if_due(
            "Mac4K",
            gpu_4k.clone(),
            3840,
            2160,
            SWITCHER_THUMBNAIL_REFRESH_INTERVAL,
        ));
        // Duplicate submit within 3s interval is throttled immediately.
        assert!(!thumb_worker.submit_if_due(
            "Mac4K",
            gpu_4k.clone(),
            3840,
            2160,
            SWITCHER_THUMBNAIL_REFRESH_INTERVAL,
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut thumb_bmp = None;
        while Instant::now() < deadline {
            if let Some((pid, bmp)) = thumb_worker.drain_completed().into_iter().next() {
                assert_eq!(pid, "Mac4K");
                thumb_bmp = Some(bmp);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let bmp = thumb_bmp.expect("background thumbnail worker must deliver thumbnail bitmap");
        assert_eq!(bmp.size(), (384, 216));
        assert_eq!(&bmp.rgba()[..4], &[0x22, 0x44, 0x88, 0xFF]);
        assert_eq!(
            gpu_4k.ui_readbacks.load(Ordering::Relaxed),
            0,
            "switcher thumbnail capture must never read GPU surface on UI thread"
        );
        assert_eq!(
            gpu_4k.bg_readbacks.load(Ordering::Relaxed),
            1,
            "switcher thumbnail capture must execute on the background worker thread"
        );

        let _ = app.viewer.stop_stream();
    }

    #[test]
    fn delayed_prewarm_stop_cannot_clear_newer_starting_attempt_or_ownership_token() {
        let _exclusive = lock_global_viewer_presentation_for_test();
        let peer = UiTarget::Peer("win-prewarm-starting".into());
        let mut viewer = RemoteViewerState::default();
        let _ = viewer.select_target(peer.clone());

        // 1. Exact monotonic prewarm request IDs: Attempt A stops late while Attempt B is Starting.
        let req_a = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        let req_b = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        viewer.begin_hub_prewarm_attempt(req_a);
        viewer.on_usp_started(req_a, 100, &peer, UspStreamMode::HybridAdaptive);
        let _ = viewer.stop_stream();

        viewer.begin_hub_prewarm_attempt(req_b);
        let pres_b = UspViewerPresentation::CpuScaled {
            width: 1280,
            height: 720,
        };
        viewer.sync_usp_viewer_presentation(Some(pres_b));
        let owner_b = viewer.viewer_presentation_owner.expect("owner B");
        assert_eq!(viewer.stream_status, UspStreamStatus::Starting);
        assert_eq!(viewer.active_stream_session_id, None);
        assert_eq!(unbezel_runtime::usp_viewer_presentation(), Some(pres_b));

        // Delayed stop from Attempt A (`req_a`, `session_id = Some(100)`) arrives while B is still
        // `Starting` (`active_stream_session_id == None`).
        viewer.on_usp_stopped(
            req_a,
            Some(100),
            &peer,
            Some("delayed stop from prewarm A".into()),
            true,
        );
        assert_eq!(
            viewer.stream_status,
            UspStreamStatus::Starting,
            "delayed stop from prewarm A must not reset newer Starting prewarm B to Idle"
        );
        assert_eq!(viewer.viewer_presentation_owner, Some(owner_b));
        assert_eq!(unbezel_runtime::usp_viewer_presentation(), Some(pres_b));
        assert!(viewer.last_error.is_none());

        // Wildcard `request_id == 0` stop with an older concrete session_id also cannot clear B
        // while B has not yet been assigned a session_id.
        viewer.on_usp_stopped(
            0,
            Some(100),
            &peer,
            Some("stale wildcard stop".into()),
            false,
        );
        assert_eq!(viewer.stream_status, UspStreamStatus::Starting);
        assert_eq!(unbezel_runtime::usp_viewer_presentation(), Some(pres_b));

        // Attempt B's Started notification succeeds cleanly.
        viewer.on_usp_started(req_b, 101, &peer, UspStreamMode::HybridAdaptive);
        assert_eq!(viewer.stream_status, UspStreamStatus::Streaming);
        assert_eq!(viewer.active_stream_session_id, Some(101));

        // 2. Pending/dormant hub prewarm floor (`begin_pending_hub_prewarm_attempt`) also rejects
        //    older `req_b` stops while Starting and latches cleanly onto `req_c >= min_id`.
        let _ = viewer.stop_stream();
        let min_c = unbezel_runtime::hub::peek_next_usp_prewarm_request_id();
        viewer.begin_pending_hub_prewarm_attempt(min_c);
        viewer.sync_usp_viewer_presentation(Some(pres_b));
        let owner_c = viewer.viewer_presentation_owner.expect("owner C");

        viewer.on_usp_stopped(req_b, Some(101), &peer, Some("late B stop".into()), true);
        assert_eq!(viewer.stream_status, UspStreamStatus::Starting);
        assert_eq!(viewer.viewer_presentation_owner, Some(owner_c));
        assert_eq!(unbezel_runtime::usp_viewer_presentation(), Some(pres_b));

        let req_c = unbezel_runtime::hub::allocate_usp_prewarm_request_id();
        assert!(req_c >= min_c);
        viewer.on_usp_started(req_c, 102, &peer, UspStreamMode::HybridAdaptive);
        assert_eq!(viewer.stream_status, UspStreamStatus::Streaming);
        assert_eq!(viewer.active_stream_request_id, req_c);
        assert_eq!(viewer.active_stream_session_id, Some(102));

        let _ = viewer.stop_stream();
        assert_eq!(unbezel_runtime::usp_viewer_presentation(), None);
    }

    #[test]
    fn starting_stream_cancel_and_handoff_use_peer_scoped_stop_never_wildcard() {
        let peer_c = UiTarget::Peer("mac-c".into());
        let peer_d = UiTarget::Peer("linux-d".into());

        // 1. Cancelling a `Starting` viewer (session_id == None) emits StopUspStreamForPeer(linux-d),
        //    NEVER wildcard StopUspStream { session_id: None }!
        let mut starting = RemoteViewerState::default();
        let _ = starting.select_target(peer_d.clone());
        let _ = starting.start_stream();
        assert_eq!(starting.stream_status, UspStreamStatus::Starting);
        assert_eq!(starting.active_stream_session_id, None);
        let cancel_cmd = starting.stop_stream();
        assert!(
            matches!(cancel_cmd, Some(UiCommand::StopUspStreamForPeer { ref target }) if *target == peer_d),
            "starting cancel must emit peer-scoped StopUspStreamForPeer: {cancel_cmd:?}"
        );

        // 2. Peer disconnect while Starting also emits peer-scoped StopUspStreamForPeer.
        let _ = starting.start_stream();
        let disc_cmd = starting.sync_target_from_snapshot(&AppSnapshot::default());
        assert!(
            matches!(disc_cmd, Some(UiCommand::StopUspStreamForPeer { ref target }) if *target == peer_d),
            "disconnect while starting must emit StopUspStreamForPeer: {disc_cmd:?}"
        );

        // 3. `handoff_stream_to` when `dst` is Starting a DIFFERENT peer cancels ONLY `dst`'s peer.
        let mut src = RemoteViewerState::default();
        let _ = src.select_target(peer_c.clone());
        let UiCommand::StartUspStream { request_id, .. } = src.start_stream().unwrap() else {
            panic!("expected StartUspStream");
        };
        src.on_usp_started(request_id, 77, &peer_c, UspStreamMode::HybridAdaptive);

        let mut dst_other = RemoteViewerState::default();
        let _ = dst_other.select_target(peer_d.clone());
        let _ = dst_other.start_stream();
        let cmds = src.handoff_stream_to(&mut dst_other);
        assert!(
            cmds.iter().any(
                |c| matches!(c, UiCommand::StopUspStreamForPeer { target } if *target == peer_d)
            ),
            "handoff over dst starting different peer must cancel dst's peer: {cmds:?}"
        );
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, UiCommand::StopUspStream { session_id: None })),
            "handoff must never emit wildcard StopUspStream(None): {cmds:?}"
        );
        assert_eq!(dst_other.active_stream_session_id, Some(77));

        // 4. `handoff_stream_to` when `dst` is Starting the SAME peer MUST NOT emit StopUspStreamForPeer!
        let mut dst_same = RemoteViewerState::default();
        let _ = dst_same.select_target(peer_c.clone());
        let _ = dst_same.start_stream();
        let same_cmds = dst_other.handoff_stream_to(&mut dst_same);
        assert!(
            !same_cmds.iter().any(|c| matches!(
                c,
                UiCommand::StopUspStream { .. } | UiCommand::StopUspStreamForPeer { .. }
            )),
            "handoff onto dst starting same peer must not cancel handed-off peer: {same_cmds:?}"
        );
        assert_eq!(dst_same.active_stream_session_id, Some(77));
        let _ = dst_same.stop_stream();
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn host_disconnect_clears_frozen_frame_stops_pointer_and_keyboard_and_shows_reconnect_card() {
        let snap = make_remote_peer_snapshot("WinHost", Platform::Windows, Vec::new());
        let mut app = RemoteControlTestApp {
            snap,
            viewer: RemoteViewerState::default(),
            commands: Vec::new(),
        };
        let target = UiTarget::Peer("WinHost".into());
        let _ = app.viewer.select_target(target.clone());
        let UiCommand::StartUspStream { request_id, .. } = app.viewer.start_stream().unwrap()
        else {
            panic!("expected StartUspStream");
        };
        app.viewer
            .on_usp_started(request_id, 55, &target, UspStreamMode::HybridAdaptive);
        app.viewer.on_usp_frame(UspUiFrame {
            request_id,
            session_id: 55,
            target: target.clone(),
            width: 320,
            height: 180,
            logical_width: 1920,
            logical_height: 1080,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::<[u8]>::from(vec![0x88; 320 * 180 * 4]),
            gpu_surface: None,
            telemetry: StreamTelemetrySnapshot {
                session_id: 55,
                fps: 60.0,
                ..StreamTelemetrySnapshot::default()
            },
        });

        let mut ctx = cpui::Context::new(Theme::light());
        let mut surface = cpui::Offscreen::new(1120.0, 720.0, 1.0).unwrap();
        ctx.frame(&mut surface, &mut app);
        assert!(app.viewer.last_frame.is_some());
        assert!(app.viewer.is_live_control_active());
        assert!(app.viewer.kb_passthrough_active);

        // 1. Host clicks「断开控制」-> UspStreamStopped arrives with `对方已主动断开远程控制`.
        app.commands.clear();
        app.viewer.on_usp_stopped(
            request_id,
            Some(55),
            &target,
            Some("对方已主动断开远程控制".to_owned()),
            true,
        );
        let release_cmds = app.viewer.take_pending_control_release();
        assert!(
            app.viewer.last_frame.is_none(),
            "host disconnect must immediately clear frozen last_frame"
        );
        assert!(
            app.viewer.last_cpu_bitmap.is_none(),
            "host disconnect must clear last_cpu_bitmap"
        );
        assert!(
            !app.viewer.is_live_control_active(),
            "live control must be inactive after host disconnect"
        );
        assert!(!app.viewer.kb_passthrough_active);
        assert!(
            release_cmds.iter().any(|c| matches!(
                c,
                UiCommand::SetRemoteWindowControl {
                    target: None,
                    keyboard_capture: false,
                }
            )),
            "host disconnect must emit SetRemoteWindowControl(None): {release_cmds:?}"
        );

        // 2. Hovering & clicking on the stage after disconnect MUST NOT emit pointer or keyboard commands.
        ctx.input.pointer = Some((560.0, 360.0));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut surface, &mut app);
        ctx.input.pressed = false;
        ctx.input.down = false;
        ctx.input.released = true;
        ctx.input.pointer = Some((600.0, 380.0));
        ctx.frame(&mut surface, &mut app);
        ctx.input.released = false;
        assert!(
            !app.commands.iter().any(|c| matches!(
                c,
                UiCommand::RemotePointerMove { .. }
                    | UiCommand::RemoteMouseButton { .. }
                    | UiCommand::SetRemoteWindowControl { target: Some(_), .. }
            )),
            "must not forward pointer/click/keyboard after host disconnect: {:?}",
            app.commands
        );

        let labels: Vec<String> = ctx
            .accessibility()
            .nodes
            .iter()
            .filter_map(|(_, n)| n.label().map(str::to_owned))
            .collect();
        assert!(
            labels.iter().any(|l| l == "对方已主动断开远程控制"),
            "status card must display host disconnect reason: {labels:?}"
        );
        assert!(
            labels.iter().any(|l| l == "重新连接"),
            "status card must offer 重新连接: {labels:?}"
        );
        assert!(
            !labels.iter().any(|l| l == "Ctrl+Alt+Del"),
            "host-disconnected status card must not offer Ctrl+Alt+Del: {labels:?}"
        );

        // 3. `on_host_disconnected_control` also tears down single-frame static screenshots.
        app.viewer.last_error = None;
        app.viewer.last_frame = Some(DecodedRemoteFrame::from_bitmap(
            target.clone(),
            Bitmap::from_rgba(4, 4, vec![0xAA; 4 * 4 * 4]).expect("valid rgba bitmap"),
            4,
            4,
            1920,
            1080,
            0,
            0.0,
            0.0,
            64,
            Instant::now(),
        ));
        app.viewer.kb_passthrough_active = true;
        app.viewer.kb_passthrough_target = Some(target.clone());
        let _ = app
            .viewer
            .on_host_disconnected_control(&target, "对方已主动断开远程控制".to_owned());
        assert!(app.viewer.last_frame.is_none());
        assert!(!app.viewer.is_live_control_active());
        assert!(!app.viewer.kb_passthrough_active);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn telemetry_popover_formats_and_renders_session_and_lifetime_traffic_within_bounds() {
        use unbezel_runtime::{PeerUspTrafficStats, UspTrafficBucket, UspTrafficSummary};

        struct TrafficViewerApp(AppSnapshot, RemoteViewerState, Vec<UiCommand>);
        impl cpui::App for TrafficViewerApp {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                render_viewer_window(ui, &self.0, &mut self.1, &mut self.2);
            }
        }

        let empty = StreamTelemetrySnapshot::default();
        assert_eq!(format_usp_session_traffic_line(&empty, None), None);
        assert!(!format_usp_telemetry_detail(&empty).contains("流量"));

        let tel = StreamTelemetrySnapshot {
            session_id: 99,
            fps: 60.0,
            bitrate_kbps: 3_500,
            rtt_us: 14_200,
            mode_label: "混合自适应".to_owned(),
            quic_fallback: true,
            rx_bytes: 18_000_000,
            tx_bytes: 256_000,
            ..StreamTelemetrySnapshot::default()
        };
        let detail = format_usp_telemetry_detail(&tel);
        assert!(detail.contains("流量 ↓") && detail.contains("↑"), "detail={detail}");
        let single_line = format_usp_session_traffic_line(&tel, Some(18_256_000)).unwrap();
        assert!(single_line.starts_with("本次流量 ") && !single_line.contains("累计"));
        let multi_line = format_usp_session_traffic_line(&tel, Some(150_000_000)).unwrap();
        assert!(multi_line.starts_with("本次流量 ") && multi_line.contains("累计 "));

        let mut snap = AppSnapshot::default();
        snap.connected_peers.push(crate::state::test_hub_peer(
            unbezel_proto::DeviceInfo::new(
                unbezel_proto::DeviceId::new("qianding"),
                "qianding",
                unbezel_proto::Platform::Windows,
                unbezel_proto::DeviceRole::Control,
                unbezel_proto::DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.0),
                unbezel_proto::DeviceCapabilities::desktop_full(),
            ),
            "a".repeat(64),
            344.0,
            0.0,
            true,
        ));
        let mut app = TrafficViewerApp(snap, RemoteViewerState::default(), Vec::new());
        let target = UiTarget::Peer("qianding".to_owned());
        app.1.select_target(target.clone());
        let start = app.1.start_stream().expect("start stream");
        let UiCommand::StartUspStream { request_id, .. } = start else {
            panic!("expected StartUspStream");
        };
        app.1
            .on_usp_started(request_id, 99, &target, UspStreamMode::HybridAdaptive);
        app.1.on_usp_frame(UspUiFrame {
            request_id,
            session_id: 99,
            target: target.clone(),
            width: 16,
            height: 9,
            logical_width: 1600,
            logical_height: 900,
            display_index: 0,
            logical_origin_x: 0.0,
            logical_origin_y: 0.0,
            rgba: Arc::from(vec![0xFFu8; 16 * 9 * 4]),
            gpu_surface: None,
            telemetry: tel.clone(),
        });
        app.1.traffic_summary = RuntimeTrafficSnapshot {
            usp: UspTrafficSummary {
                total: UspTrafficBucket {
                    rx_bytes: 148_000_000,
                    tx_bytes: 2_000_000,
                    direct_bytes: 150_000_000,
                    relay_bytes: 0,
                    sessions: 12,
                },
                peers: vec![PeerUspTrafficStats {
                    peer_id: "qianding".to_owned(),
                    totals: UspTrafficBucket {
                        rx_bytes: 148_000_000,
                        tx_bytes: 2_000_000,
                        direct_bytes: 150_000_000,
                        relay_bytes: 0,
                        sessions: 12,
                    },
                }],
                ..UspTrafficSummary::default()
            },
            bulk_bytes_rx: 0,
            bulk_bytes_tx: 0,
        };

        let mut theme = crate::unbezel_theme();
        theme.motion = 0.0;
        let mut ctx = cpui::Context::new(theme);
        let mut surface = cpui::Offscreen::new(960., 600., 1.).unwrap();
        ctx.frame(&mut surface, &mut app);
        let pill = format_usp_telemetry_compact(&tel);
        click_label(&mut ctx, &mut surface, &mut app, pill.as_str());
        assert!(app.1.popover_open);

        let nodes = ctx.accessibility().nodes;
        let traffic_node = nodes
            .iter()
            .find(|(_, n)| {
                n.label() == Some(multi_line.as_str()) || n.value() == Some(multi_line.as_str())
            })
            .and_then(|(_, n)| n.bounds())
            .unwrap_or_else(|| panic!("expected traffic line {multi_line:?} in popover"));
        assert!(
            traffic_node.x0 >= 0.0 && traffic_node.x1 <= 960.5 && traffic_node.y1 <= 600.5,
            "traffic line overflowed popover bounds: {traffic_node:?}"
        );
    }

    #[test]
    fn windows_stage_overlay_guard_yields_for_menus_banners_uipi_and_latency_hud() {
        let mut viewer = RemoteViewerState::default();
        assert!(!viewer.has_windows_stage_overlay(false));

        // 1. Header popovers & floating IME pill
        viewer.popover_open = true;
        assert!(viewer.has_windows_stage_overlay(false));
        viewer.popover_open = false;

        viewer.hotkeys_open = true;
        assert!(viewer.has_windows_stage_overlay(false));
        viewer.hotkeys_open = false;

        viewer.ime_open = true;
        assert!(viewer.has_windows_stage_overlay(false));
        viewer.ime_open = false;

        // 2. Stage-top file drop feedback & active file hover
        viewer.drop_feedback = Some(("已发送 1 个文件".to_owned(), Instant::now()));
        assert!(viewer.has_windows_stage_overlay(false));
        viewer.drop_feedback = None;

        assert!(viewer.has_windows_stage_overlay(true));

        // 3. Stale-frame error toast
        viewer.last_error = Some("连接超时".to_owned());
        assert!(viewer.has_windows_stage_overlay(false));
        viewer.last_error = None;

        // 4. UIPI elevated-window warning (yields until dismissed for that peer)
        viewer.peer_uipi_warning =
            Some(("win-peer".to_owned(), "远端处于管理员窗口".to_owned(), 2));
        assert!(viewer.has_windows_stage_overlay(false));
        viewer.peer_uipi_dismissed = Some(("other-peer".to_owned(), 2));
        assert!(viewer.has_windows_stage_overlay(false));
        viewer.peer_uipi_dismissed = Some(("win-peer".to_owned(), 2));
        assert!(!viewer.has_windows_stage_overlay(false));
        viewer.peer_uipi_warning = None;
        viewer.peer_uipi_dismissed = None;

        // 5. Bottom-left latency HUD
        viewer.latency_hud_enabled = true;
        assert!(viewer.has_windows_stage_overlay(false));
        viewer.latency_hud_enabled = false;

        assert!(!viewer.has_windows_stage_overlay(false));
    }
}
