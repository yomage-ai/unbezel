//! Shared signed listener and multi-peer desktop hub for Android, iOS and iPadOS.
//! Only native discovery supplies addresses. The hub owns all active connections.
mod input;

pub use input::{
    LatestUspCursor, LatestUspFrame, UspCursorCallback, UspFrameCallback,
    coerce_mobile_stream_mode_for_caps, key_code_to_canonical_name,
    mobile_audio_playback_supported, mobile_has_hw_video_decoder, mouse_button_from_code,
    parse_key_code, parse_stream_mode,
};
pub use unbezel_stream_hw::{MobileNativeSurface, ViewportTransform};

use input::{FastInputController, FastRouteInfo};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{self, Instant, timeout},
};
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_proto::{
    ControlMessage, DeviceId, DeviceInfo, DeviceNotification, DeviceNotificationDismiss,
    DisplaySpec, Edge, ImageFormat, InlineClipboard, KeyCode, MouseButton, PROTOCOL_VERSION,
    PayloadId, PayloadKind, PayloadOffer, PeerAccessPolicy, PeerRelation, PermissionPolicy,
    Platform, PrivacyCurtainConfig, PrivacyCurtainState, RemoteDisplayInfo, ScreenCaptureRequest,
    format_mac_address, parse_mac_address,
};
use unbezel_stream_hw::{
    DirtyRect, FrameSurface, GpuComposeTiming, HardwareCursorOverlay, HeadlessMobilePresenter,
    HwResult, HybridOverlayInput, MobileSurfacePresenter, PlatformVsyncTracker,
};
use unbezel_transport::{
    ConnectionPath, NodeIdentity, PeerFingerprint, PeerSession, PersonalLink, QuicConfig, QuicNode,
    RelayProbeReport, TrustStore, storage::write_atomic,
};

use crate::{
    DEFAULT_MOBILE_AUTO_CLIPBOARD_MAX_BYTES, DeskHubClient, DeskHubHandle, DeskHubRuntime,
    HubCommand, HubConfig, HubNotification, MAX_INLINE_CLIPBOARD_BYTES, PlatformServices,
    UnbezelLogStore, UspStreamRequest,
    clipboard_pull::{
        self, ClipboardPullHeader, ClipboardPullPreference, ClipboardPullRequest,
        ClipboardPullResult, DEFAULT_CLIPBOARD_PULL_BYTES, MAX_CLIPBOARD_PULL_BYTES,
    },
    hub::{CLIPBOARD_INLINE_ACK_PREFIX, CLIPBOARD_INLINE_CAP_PROBE},
    mobile_link,
    personal::{
        PersonalSpace, WorkspaceRelayInput,
        table::Tables,
        updates::{UpdateInfo, UpdateTarget, Updates, now_ms},
    },
    usp_stream::{ViewerPresentationHandle, allocate_usp_viewer_presentation_owner},
    wan_relay::{
        WanDiscoveredPeer, WanPeerReachability, WanPeerStatus, WanRelayClient, WanRelayConfig,
        WanRelayEvent, WanRelayHandle, WanRelaySecret, WanRelayStatus, apply_relay_uri,
        build_relay_endpoint, build_relay_endpoint_for_probe, effective_wan_relay_config,
        format_relay_uri, local_relay_to_workspace_input, redact_relay_secret,
    },
};

type Emit = Arc<dyn Fn(Value) + Send + Sync>;
type Result<T> = std::result::Result<T, String>;

#[derive(Deserialize)]
struct Address {
    code: String,
    addr: SocketAddr,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Request {
    ReportUpdate {
        info: UpdateInfo,
    },
    InstallUpdates {
        targets: Vec<UpdateTarget>,
    },
    Table {
        request: Value,
    },
    Nearby {
        peers: Vec<Address>,
    },
    Refresh,
    Wake {
        background_ms: u64,
    },
    Pair {
        code: String,
        #[serde(default)]
        addr: Option<SocketAddr>,
        #[serde(default)]
        relay_fingerprint: Option<String>,
    },
    Respond {
        token: u64,
        accept: bool,
    },
    Pause {
        fingerprint: String,
        paused: bool,
    },
    Remove {
        fingerprint: String,
    },
    Leave,
    Retry,
    Permission {
        allow: bool,
        #[serde(default)]
        file_read: bool,
        #[serde(default)]
        file_write: bool,
        #[serde(default)]
        command_exec: bool,
        #[serde(default)]
        allowed_file_roots: Vec<String>,
    },
    Publish {
        #[serde(default)]
        sequence: Option<u64>,
    },
    Paste {
        token: String,
    },
    File {
        target: String,
        path: PathBuf,
    },
    Take {
        token: u64,
    },
    Screen {
        target: String,
        request: u64,
    },
    Click {
        target: String,
        x: f32,
        y: f32,
        button: u8,
        count: u8,
    },
    Scroll {
        target: String,
        dx: f32,
        dy: f32,
    },
    Text {
        target: String,
        text: String,
    },
    SaveRelayConfig {
        enabled: bool,
        #[serde(default)]
        mode: String,
        #[serde(default)]
        control_addr: String,
        #[serde(default)]
        tls_sha256_pin: String,
        #[serde(default)]
        node_name: String,
        #[serde(default)]
        bearer_token: Option<String>,
        #[serde(default)]
        clear_token: bool,
        #[serde(default = "default_true")]
        on_demand_only: bool,
        #[serde(default = "default_true")]
        sync_clipboard_over_wan: bool,
        #[serde(default = "default_true")]
        auto_upgrade_lan: bool,
        #[serde(default = "default_true")]
        enable_p2p: bool,
    },
    ImportRelayUri {
        uri: String,
    },
    ExportRelayUri,
    TestRelayConnection {
        #[serde(default)]
        control_addr: Option<String>,
        #[serde(default)]
        tls_sha256_pin: Option<String>,
        #[serde(default)]
        bearer_token: Option<String>,
    },
    ConnectWanPeer {
        fingerprint: String,
        #[serde(default)]
        open_stream: bool,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        max_width: Option<u32>,
        #[serde(default)]
        target_fps: Option<u32>,
        #[serde(default)]
        display_index: Option<u32>,
        #[serde(default)]
        enable_audio: Option<bool>,
    },
    StartRemoteStream {
        target: String,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        max_width: Option<u32>,
        #[serde(default)]
        target_fps: Option<u32>,
        #[serde(default)]
        display_index: Option<u32>,
        #[serde(default)]
        enable_audio: Option<bool>,
    },
    StopRemoteStream,
    SetStreamAudioMuted {
        muted: bool,
    },
    SetAdaptiveDisplay {
        target: String,
        enabled: bool,
        #[serde(default)]
        width: u32,
        #[serde(default)]
        height: u32,
        #[serde(default)]
        scale_factor: f32,
        #[serde(default)]
        display_index: u32,
    },
    WakeRemoteDisplay {
        target: String,
        #[serde(default)]
        open_stream: bool,
    },
    SwitchWorkspaceTarget {
        target: String,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        max_width: Option<u32>,
        #[serde(default)]
        target_fps: Option<u32>,
        #[serde(default)]
        display_index: Option<u32>,
        #[serde(default)]
        enable_audio: Option<bool>,
    },
    SetRemoteControl {
        #[serde(default)]
        target: Option<String>,
        #[serde(default)]
        keyboard_capture: bool,
    },
    RemotePointerMove {
        target: String,
        normalized_x: f32,
        normalized_y: f32,
    },
    RemoteMouseButton {
        target: String,
        normalized_x: f32,
        normalized_y: f32,
        button: u8,
        down: bool,
    },
    RemoteScrollAt {
        target: String,
        normalized_x: f32,
        normalized_y: f32,
        dx: f32,
        dy: f32,
    },
    RemoteKey {
        target: String,
        code: String,
        down: bool,
    },
    RemoteHotkey {
        target: String,
        #[serde(default)]
        modifiers: Vec<String>,
        key: String,
    },
    RemoteReleaseAllInput,
    PublishDeviceNotification {
        notification: DeviceNotification,
        #[serde(default)]
        target: Option<String>,
    },
    DismissDeviceNotification {
        dismiss: DeviceNotificationDismiss,
        #[serde(default)]
        target: Option<String>,
    },
    /// Session-level controlled-side privacy curtain and lock-on-disconnect switch.
    SetPrivacyCurtain {
        target: String,
        #[serde(default)]
        mask_display: bool,
        #[serde(default)]
        lock_on_disconnect: bool,
    },
    /// Live controllable <-> view-only toggle (switching to view-only immediately releases all keys/buttons).
    SetViewOnly {
        view_only: bool,
    },
    /// Mobile app foreground/background lifecycle signal replacing crude 35s timeout teardown.
    SetAppForeground {
        foreground: bool,
    },
    /// Mobile network interface change signal (Wi-Fi <-> 5G), debounced 300ms before UBRC rebind/reconnect.
    NetworkChanged {
        interface_epoch: u64,
    },
    /// M3: Same-Personal-Space Wake-on-LAN (direct LAN broadcast or via online Personal LAN proxy).
    WakeOnLan {
        target_fingerprint: String,
        #[serde(default)]
        mac_address: Option<String>,
        #[serde(default)]
        broadcast_ipv4: Option<String>,
    },
    /// M3: Opt-in (default OFF) toggle for receiving away desktop -> mobile metadata-only notifications.
    SetAwayDesktopNotifications {
        enabled: bool,
    },
    /// UU-style relative mouse movement delta over JSON fallback.
    RemotePointerDelta {
        target: String,
        dx: f32,
        dy: f32,
    },
    /// UU-style mouse button press/release at current remote cursor position.
    RemoteRelativeMouseButton {
        target: String,
        button: u8,
        down: bool,
    },
    /// UU-style scroll at current remote cursor position.
    RemoteRelativeScroll {
        target: String,
        dx: f32,
        dy: f32,
    },
    /// Toggles `DeskEngine` relative pointer lock mode for a remote target.
    SetRemoteRelativeLock {
        #[serde(default)]
        target: Option<String>,
        #[serde(default)]
        locked: bool,
    },
}

const fn default_true() -> bool {
    true
}

type LiveClipboardPeerEntry = (DeviceId, u64, String, String, Platform);
type LiveClipboardPeersReply = (DeskHubClient, Vec<LiveClipboardPeerEntry>);
type ClipboardFreshnessRank = (u8, std::cmp::Reverse<i64>, u8, u8, String);

static CLIPBOARD_MONOTONIC_EPOCH: std::sync::OnceLock<std::time::Instant> =
    std::sync::OnceLock::new();

/// Process-local monotonic clock in milliseconds used to normalize clipboard `age_ms` across
/// sequential live, cached-oneshot, and Bonjour passes onto a single timeline.
#[must_use]
pub fn clipboard_monotonic_now_ms() -> i64 {
    let origin = CLIPBOARD_MONOTONIC_EPOCH.get_or_init(std::time::Instant::now);
    i64::try_from(origin.elapsed().as_millis()).unwrap_or(i64::MAX)
}

fn normalize_copied_at_ms(age_ms: Option<u64>, observed_now_ms: i64) -> Option<i64> {
    age_ms.map(|age| observed_now_ms.saturating_sub(i64::try_from(age).unwrap_or(i64::MAX)))
}

enum ActorCmd {
    Json(Request),
    Screen {
        display: DisplaySpec,
        active: bool,
    },
    PushOtp {
        code: String,
        sender: Option<String>,
        targets: Vec<(DeviceId, u64, String)>,
        expires_at: Instant,
        reply: oneshot::Sender<Vec<String>>,
    },
    PublishDeviceNotification {
        notification: DeviceNotification,
        target: Option<String>,
    },
    DismissDeviceNotification {
        dismiss: DeviceNotificationDismiss,
        target: Option<String>,
    },
    SnapshotLiveClipboardPeers {
        reply: oneshot::Sender<LiveClipboardPeersReply>,
    },
    AcquireOneshotClipboardLease {
        fps: Vec<String>,
        reply: oneshot::Sender<(HashSet<String>, HashSet<String>, u64)>,
    },
    ReleaseOneshotClipboardLease {
        lease_id: u64,
    },
    EvictStaleClipboardPeer {
        fp: String,
        generation: u64,
        reply: oneshot::Sender<bool>,
    },
}

/// Outcome of an on-demand desktop clipboard snapshot pull (used by iOS Shortcuts `AppIntent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopClipboardFetchStatus {
    Fetched {
        mime_type: String,
        bytes: Vec<u8>,
        digest: String,
        source_fp: String,
        source_name: String,
        age_ms: Option<u64>,
        copied_at_ms: Option<i64>,
    },
    Unchanged {
        mime_type: String,
        digest: String,
        byte_len: u64,
        source_fp: String,
        source_name: String,
        age_ms: Option<u64>,
        copied_at_ms: Option<i64>,
    },
    Empty,
    TooLarge {
        byte_len: u64,
        source_fp: String,
        source_name: String,
    },
    Denied {
        source_fp: String,
        source_name: String,
    },
    Offline,
    Blocked,
}

/// Aggregated report from querying live or one-shot Personal Space desktop peers for clipboard content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopClipboardFetchReport {
    pub status: DesktopClipboardFetchStatus,
    /// Lowercase full hex fingerprints of peers that answered the pull request.
    pub responded_fps: Vec<String>,
    /// Lowercase full hex fingerprints of eligible desktops currently holding a healthy live
    /// connection (including non-responders). One-shot fallback must never dial these peers.
    pub live_fps: Vec<String>,
    /// Eligible (non-paused, matching target filter) desktop Personal Space peers not yet reached.
    pub remaining_eligible: usize,
}

/// Outcome of a live or one-shot SMS OTP push across Personal Space peers.
#[derive(Debug, Clone, Default)]
pub struct OtpDeliveryReport {
    /// Lowercase full hex fingerprints of peers whose receipt was confirmed.
    pub confirmed_fps: Vec<String>,
    /// Eligible (non-paused) Personal Space members not yet confirmed.
    pub remaining_eligible: usize,
}

type LiveTargets = Arc<OrderedMutex<Vec<(DeviceId, u64, String)>>>;

const IDENTITY_MAT4_F32: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, //
    0.0, 1.0, 0.0, 0.0, //
    0.0, 0.0, 1.0, 0.0, //
    0.0, 0.0, 0.0, 1.0, //
];

fn new_atomic_mat4() -> Arc<[AtomicU32; 16]> {
    Arc::new(IDENTITY_MAT4_F32.map(|v| AtomicU32::new(v.to_bits())))
}

#[cfg(target_os = "android")]
enum AndroidPresenterInner {
    Gles(Box<unbezel_stream_hw::AndroidGlesPresenter>),
    Headless(HeadlessMobilePresenter),
}

#[cfg(target_os = "ios")]
enum IosPresenterInner {
    Metal(Box<unbezel_stream_hw::IosMetalPresenter>),
    Headless(HeadlessMobilePresenter),
}

/// Platform-dispatched mobile GPU presenter adapter holding lock-free Android OES state mirrors
/// alongside the real Metal (`iOS`), GLES3 (`Android`), or `HeadlessMobilePresenter` (desktop tests).
struct MobileGpuPresenterAdapter {
    #[cfg(target_os = "ios")]
    inner: IosPresenterInner,
    #[cfg(target_os = "android")]
    inner: AndroidPresenterInner,
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    inner: HeadlessMobilePresenter,
    #[cfg(target_os = "android")]
    oes_tex_id: Arc<AtomicU32>,
    #[cfg(target_os = "android")]
    oes_matrix: Arc<[AtomicU32; 16]>,
    #[cfg(target_os = "android")]
    oes_matrix_dirty: Arc<AtomicBool>,
}

impl std::fmt::Debug for MobileGpuPresenterAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MobileGpuPresenterAdapter")
            .field("backend", &self.backend_name())
            .field("attached", &self.is_attached())
            .finish()
    }
}

impl MobileGpuPresenterAdapter {
    fn new(
        #[cfg_attr(not(target_os = "android"), allow(unused_variables))] oes_tex_id: &Arc<
            AtomicU32,
        >,
        #[cfg_attr(not(target_os = "android"), allow(unused_variables))] oes_matrix: &Arc<
            [AtomicU32; 16],
        >,
        #[cfg_attr(not(target_os = "android"), allow(unused_variables))] oes_matrix_dirty: &Arc<
            AtomicBool,
        >,
    ) -> Self {
        #[cfg(target_os = "ios")]
        {
            let inner = match unbezel_stream_hw::IosMetalPresenter::new() {
                Ok(metal) => IosPresenterInner::Metal(Box::new(metal)),
                Err(_) => IosPresenterInner::Headless(HeadlessMobilePresenter::new()),
            };
            Self { inner }
        }
        #[cfg(target_os = "android")]
        {
            let inner = match unbezel_stream_hw::AndroidGlesPresenter::new() {
                Ok(gles) => AndroidPresenterInner::Gles(Box::new(gles)),
                Err(_) => AndroidPresenterInner::Headless(HeadlessMobilePresenter::new()),
            };
            Self {
                inner,
                oes_tex_id: Arc::clone(oes_tex_id),
                oes_matrix: Arc::clone(oes_matrix),
                oes_matrix_dirty: Arc::clone(oes_matrix_dirty),
            }
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        {
            Self {
                inner: HeadlessMobilePresenter::new(),
            }
        }
    }

    #[cfg(target_os = "android")]
    fn flush_oes_matrix_if_dirty(&mut self) {
        if self.oes_matrix_dirty.swap(false, Ordering::AcqRel)
            && let AndroidPresenterInner::Gles(ref mut gles) = self.inner
        {
            let mut mat = [0.0f32; 16];
            for (dst, src) in mat.iter_mut().zip(self.oes_matrix.iter()) {
                *dst = f32::from_bits(src.load(Ordering::Relaxed));
            }
            gles.set_oes_transform_matrix(mat);
        }
    }
}

impl MobileSurfacePresenter for MobileGpuPresenterAdapter {
    fn backend_name(&self) -> &'static str {
        #[cfg(target_os = "ios")]
        match &self.inner {
            IosPresenterInner::Metal(p) => p.backend_name(),
            IosPresenterInner::Headless(p) => p.backend_name(),
        }
        #[cfg(target_os = "android")]
        match &self.inner {
            AndroidPresenterInner::Gles(p) => p.backend_name(),
            AndroidPresenterInner::Headless(p) => p.backend_name(),
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        self.inner.backend_name()
    }

    fn attach_surface(
        &mut self,
        surface: MobileNativeSurface,
        width: u32,
        height: u32,
        scale: f32,
    ) -> HwResult<()> {
        #[cfg(target_os = "ios")]
        match &mut self.inner {
            IosPresenterInner::Metal(p) => p.attach_surface(surface, width, height, scale),
            IosPresenterInner::Headless(p) => p.attach_surface(surface, width, height, scale),
        }
        #[cfg(target_os = "android")]
        {
            let res = match &mut self.inner {
                AndroidPresenterInner::Gles(p) => p.attach_surface(surface, width, height, scale),
                AndroidPresenterInner::Headless(p) => {
                    p.attach_surface(surface, width, height, scale)
                }
            };
            if res.is_ok() {
                let tex_id = match &self.inner {
                    AndroidPresenterInner::Gles(p) => p.external_oes_texture_id(),
                    AndroidPresenterInner::Headless(_) => 0,
                };
                self.oes_tex_id.store(tex_id, Ordering::Release);
            } else {
                self.oes_tex_id.store(0, Ordering::Release);
            }
            res
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        self.inner.attach_surface(surface, width, height, scale)
    }

    fn resize(&mut self, width: u32, height: u32, scale: f32) -> HwResult<()> {
        #[cfg(target_os = "ios")]
        match &mut self.inner {
            IosPresenterInner::Metal(p) => p.resize(width, height, scale),
            IosPresenterInner::Headless(p) => p.resize(width, height, scale),
        }
        #[cfg(target_os = "android")]
        {
            self.flush_oes_matrix_if_dirty();
            match &mut self.inner {
                AndroidPresenterInner::Gles(p) => p.resize(width, height, scale),
                AndroidPresenterInner::Headless(p) => p.resize(width, height, scale),
            }
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        self.inner.resize(width, height, scale)
    }

    fn set_viewport_transform(&mut self, transform: ViewportTransform) {
        #[cfg(target_os = "ios")]
        match &mut self.inner {
            IosPresenterInner::Metal(p) => p.set_viewport_transform(transform),
            IosPresenterInner::Headless(p) => p.set_viewport_transform(transform),
        }
        #[cfg(target_os = "android")]
        {
            self.flush_oes_matrix_if_dirty();
            match &mut self.inner {
                AndroidPresenterInner::Gles(p) => p.set_viewport_transform(transform),
                AndroidPresenterInner::Headless(p) => p.set_viewport_transform(transform),
            }
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        self.inner.set_viewport_transform(transform);
    }

    fn viewport_transform(&self) -> ViewportTransform {
        #[cfg(target_os = "ios")]
        match &self.inner {
            IosPresenterInner::Metal(p) => p.viewport_transform(),
            IosPresenterInner::Headless(p) => p.viewport_transform(),
        }
        #[cfg(target_os = "android")]
        match &self.inner {
            AndroidPresenterInner::Gles(p) => p.viewport_transform(),
            AndroidPresenterInner::Headless(p) => p.viewport_transform(),
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        self.inner.viewport_transform()
    }

    fn update_cursor(&mut self, cursor: HardwareCursorOverlay) {
        #[cfg(target_os = "ios")]
        match &mut self.inner {
            IosPresenterInner::Metal(p) => p.update_cursor(cursor),
            IosPresenterInner::Headless(p) => p.update_cursor(cursor),
        }
        #[cfg(target_os = "android")]
        {
            self.flush_oes_matrix_if_dirty();
            match &mut self.inner {
                AndroidPresenterInner::Gles(p) => p.update_cursor(cursor),
                AndroidPresenterInner::Headless(p) => p.update_cursor(cursor),
            }
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        self.inner.update_cursor(cursor);
    }

    fn present_hybrid(
        &mut self,
        video_surface: &dyn FrameSurface,
        overlay: Option<HybridOverlayInput<'_>>,
        dirty_rects: &[DirtyRect],
        cas_sharpness: f32,
    ) -> HwResult<GpuComposeTiming> {
        #[cfg(target_os = "ios")]
        match &mut self.inner {
            IosPresenterInner::Metal(p) => {
                p.present_hybrid(video_surface, overlay, dirty_rects, cas_sharpness)
            }
            IosPresenterInner::Headless(p) => {
                p.present_hybrid(video_surface, overlay, dirty_rects, cas_sharpness)
            }
        }
        #[cfg(target_os = "android")]
        {
            self.flush_oes_matrix_if_dirty();
            match &mut self.inner {
                AndroidPresenterInner::Gles(p) => {
                    p.present_hybrid(video_surface, overlay, dirty_rects, cas_sharpness)
                }
                AndroidPresenterInner::Headless(p) => {
                    p.present_hybrid(video_surface, overlay, dirty_rects, cas_sharpness)
                }
            }
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        self.inner
            .present_hybrid(video_surface, overlay, dirty_rects, cas_sharpness)
    }

    fn present_rgba_dirty(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
        dirty_rects: &[DirtyRect],
    ) -> HwResult<GpuComposeTiming> {
        #[cfg(target_os = "ios")]
        match &mut self.inner {
            IosPresenterInner::Metal(p) => p.present_rgba_dirty(rgba, width, height, dirty_rects),
            IosPresenterInner::Headless(p) => {
                p.present_rgba_dirty(rgba, width, height, dirty_rects)
            }
        }
        #[cfg(target_os = "android")]
        {
            self.flush_oes_matrix_if_dirty();
            match &mut self.inner {
                AndroidPresenterInner::Gles(p) => {
                    p.present_rgba_dirty(rgba, width, height, dirty_rects)
                }
                AndroidPresenterInner::Headless(p) => {
                    p.present_rgba_dirty(rgba, width, height, dirty_rects)
                }
            }
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        self.inner
            .present_rgba_dirty(rgba, width, height, dirty_rects)
    }

    fn read_last_frame_bgra_into(&mut self, dst: &mut [u8]) -> HwResult<(u32, u32)> {
        #[cfg(target_os = "ios")]
        match &mut self.inner {
            IosPresenterInner::Metal(p) => p.read_last_frame_bgra_into(dst),
            IosPresenterInner::Headless(p) => p.read_last_frame_bgra_into(dst),
        }
        #[cfg(target_os = "android")]
        match &mut self.inner {
            AndroidPresenterInner::Gles(p) => p.read_last_frame_bgra_into(dst),
            AndroidPresenterInner::Headless(p) => p.read_last_frame_bgra_into(dst),
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        self.inner.read_last_frame_bgra_into(dst)
    }

    fn is_attached(&self) -> bool {
        #[cfg(target_os = "ios")]
        match &self.inner {
            IosPresenterInner::Metal(p) => p.is_attached(),
            IosPresenterInner::Headless(p) => p.is_attached(),
        }
        #[cfg(target_os = "android")]
        match &self.inner {
            AndroidPresenterInner::Gles(p) => p.is_attached(),
            AndroidPresenterInner::Headless(p) => p.is_attached(),
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        self.inner.is_attached()
    }

    fn detach_sync(&mut self) {
        #[cfg(target_os = "ios")]
        match &mut self.inner {
            IosPresenterInner::Metal(p) => p.detach_sync(),
            IosPresenterInner::Headless(p) => p.detach_sync(),
        }
        #[cfg(target_os = "android")]
        {
            match &mut self.inner {
                AndroidPresenterInner::Gles(p) => p.detach_sync(),
                AndroidPresenterInner::Headless(p) => p.detach_sync(),
            }
            self.oes_tex_id.store(0, Ordering::Release);
        }
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        self.inner.detach_sync();
    }
}

/// Owns the mobile GPU presenter (`LockRank::LEAF`) and `PlatformVsyncTracker` registration with
/// `ViewerPresentationHandle`. Automatically detaches synchronously and unregisters on final drop.
struct MobileGpuRegistration {
    owner_id: u64,
    attached: Arc<AtomicBool>,
    presenter: Arc<OrderedMutex<Box<dyn MobileSurfacePresenter>>>,
    vsync: Arc<PlatformVsyncTracker>,
    android_oes_tex_id: Arc<AtomicU32>,
    android_oes_matrix: Arc<[AtomicU32; 16]>,
    android_oes_matrix_dirty: Arc<AtomicBool>,
}

impl MobileGpuRegistration {
    fn new() -> Self {
        let owner_id = allocate_usp_viewer_presentation_owner();
        let attached = Arc::new(AtomicBool::new(false));
        let android_oes_tex_id = Arc::new(AtomicU32::new(0));
        let android_oes_matrix = new_atomic_mat4();
        let android_oes_matrix_dirty = Arc::new(AtomicBool::new(false));
        let adapter = MobileGpuPresenterAdapter::new(
            &android_oes_tex_id,
            &android_oes_matrix,
            &android_oes_matrix_dirty,
        );
        let presenter: Arc<OrderedMutex<Box<dyn MobileSurfacePresenter>>> =
            Arc::new(OrderedMutex::new(
                Box::new(adapter),
                LockRank::LEAF,
                "MobileSpace::gpu_presenter",
            ));
        let vsync = Arc::new(PlatformVsyncTracker::new());
        ViewerPresentationHandle::register_mobile_gpu_presenter(
            owner_id,
            Arc::clone(&attached),
            Arc::clone(&presenter),
            Arc::clone(&vsync),
        );
        Self {
            owner_id,
            attached,
            presenter,
            vsync,
            android_oes_tex_id,
            android_oes_matrix,
            android_oes_matrix_dirty,
        }
    }

    fn detach_sync(&self) {
        // Flip the lock-free gate BEFORE locking the presenter so no new receiver frame submits
        // after detach begins (`MobileLifecycle.tla::NoGpuSubmitAfterDetach`).
        self.attached.store(false, Ordering::Release);
        if let Ok(mut guard) = self.presenter.lock() {
            guard.detach_sync();
        }
        self.android_oes_tex_id.store(0, Ordering::Release);
    }
}

impl Drop for MobileGpuRegistration {
    fn drop(&mut self) {
        // Never unwrap/expect locks inside Drop (`static_invariants.rs`).
        self.detach_sync();
        ViewerPresentationHandle::unregister_mobile_gpu_presenter(self.owner_id);
    }
}

#[derive(Clone)]
pub struct MobileSpace {
    #[cfg(test)]
    tables: Tables,
    #[cfg(test)]
    initial_node: QuicNode,
    identity: NodeIdentity,
    space: PersonalSpace,
    live_targets: LiveTargets,
    logs: Arc<UnbezelLogStore>,
    tx: mpsc::UnboundedSender<ActorCmd>,
    port: Arc<AtomicU16>,
    latest_frame: Arc<OrderedMutex<Option<LatestUspFrame>>>,
    latest_cursor: Arc<OrderedMutex<LatestUspCursor>>,
    active_stream_route: Arc<OrderedMutex<Option<String>>>,
    gpu: Arc<MobileGpuRegistration>,
    fast_input: Arc<FastInputController>,
}

impl std::fmt::Debug for MobileSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MobileSpace")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

fn listen(local: &DeviceInfo, identity: &NodeIdentity) -> Result<(QuicNode, u16)> {
    let node = QuicNode::bind(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        local.clone(),
        identity.clone(),
        TrustStore::allow_pairing_tofu(),
        QuicConfig::app_listener(),
    )
    .map_err(|e| e.to_string())?;
    let port = node.local_addr().map_err(|e| e.to_string())?.port();
    Ok((node, port))
}

impl MobileSpace {
    /// Keep the original device identity on upgrades. Losing an enrolled
    /// identity must not silently replace it.
    pub fn load(path: &std::path::Path, id: &str) -> Result<(NodeIdentity, PersonalSpace)> {
        let roster = path.with_file_name("personal-space-v1.json");
        let identity = if roster.try_exists().map_err(|e| e.to_string())? {
            NodeIdentity::load_from_file(path)
        } else {
            NodeIdentity::load_or_create(path, id)
        }
        .map_err(|e| e.to_string())?;
        let space = PersonalSpace::open(roster, identity.clone())?;
        Ok((identity, space))
    }

    pub fn start(
        local: DeviceInfo,
        identity: NodeIdentity,
        space: PersonalSpace,
        services: PlatformServices,
        inbox: PathBuf,
        emit: impl Fn(Value) + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::start_with_frame_callback(local, identity, space, services, inbox, emit, None)
    }

    #[allow(clippy::too_many_lines)]
    pub fn start_with_frame_callback(
        local: DeviceInfo,
        identity: NodeIdentity,
        space: PersonalSpace,
        services: PlatformServices,
        inbox: PathBuf,
        emit: impl Fn(Value) + Send + Sync + 'static,
        frame_callback: Option<UspFrameCallback>,
    ) -> Result<Self> {
        // Native file pickers can outlive the engine. Do not reuse their
        // connection/approval tokens after a service or process restart.
        let mut seed = [0; 8];
        SystemRandom::new()
            .fill(&mut seed)
            .map_err(|e| e.to_string())?;
        let emit: Emit = Arc::new(emit);
        let events = emit.clone();
        let tables = Tables::open(
            space.clone(),
            &local,
            inbox.clone(),
            Arc::new(move |payload| {
                events(json!({"type":"personal","event":"table","payload":payload}));
            }),
        );
        let local_fp = identity.fingerprint().full_hex();
        let (node, port) = listen(&local, &identity)?;
        let port = Arc::new(AtomicU16::new(port));
        let logs = Arc::new(UnbezelLogStore::in_memory_only());
        let mut config = HubConfig::new(Edge::Top, inbox);
        config.log_store = Some(logs.clone());
        config.personal_space = Some(space.clone());
        config.allow_agent = false;
        config.permission_policy = PermissionPolicy::default();
        // Native clipboard callbacks publish explicit changes. Polling on foreground
        // would replay copies made offline and trigger system paste prompts.
        config.poll_local_clipboard = false;
        config.auto_materialize_clipboard_max_bytes = DEFAULT_MOBILE_AUTO_CLIPBOARD_MAX_BYTES;
        let (platform_events_tx, platform_events_rx) = mpsc::unbounded_channel();
        let hub = DeskHubRuntime::spawn(local.clone(), services, platform_events_rx, config)?;

        let relay_config_path = space.path().with_file_name("relay-config.json");
        let relay_secret_path = space.path().with_file_name("relay-secret.json");
        let mut local_relay_config =
            WanRelayConfig::load_from_path(&relay_config_path).unwrap_or_default();
        let mut local_relay_secret =
            WanRelaySecret::load_from_path(&relay_secret_path).unwrap_or_default();
        let was_joined = space.joined();
        if was_joined {
            let consume_bootstrap = if space.workspace_relay().is_some() {
                true
            } else if space.is_initial_relay_sync_pending() {
                false
            } else if let Some(seed) =
                local_relay_to_workspace_input(&local_relay_config, &local_relay_secret)
            {
                match space.seed_workspace_relay_if_absent(seed) {
                    Ok(true) => true,
                    Ok(false) => space.workspace_relay().is_some(),
                    Err(err) => {
                        logs.record(
                            "warn",
                            "wan_relay",
                            format!("升级迁移本机跨网中继配置失败，已保留原凭据：{err}"),
                        );
                        false
                    }
                }
            } else {
                true
            };
            if consume_bootstrap {
                purge_local_bootstrap_relay_files(
                    &mut local_relay_config,
                    &mut local_relay_secret,
                    &relay_config_path,
                    &relay_secret_path,
                );
            }
        }
        let (relay_config, relay_secret, relay_workspace_synced) =
            effective_wan_relay_config(&space, &local_relay_config, &local_relay_secret);
        if relay_config.enabled && relay_config.mode == "custom" {
            let ep = build_relay_endpoint(&relay_config, &relay_secret).ok();
            let _ = hub.client().update_relay_endpoint(ep);
        }
        let relay = WanRelayClient::spawn(
            local.clone(),
            identity.clone(),
            space.clone(),
            local_relay_config.clone(),
            local_relay_secret.clone(),
        );

        let fast_input = Arc::new(FastInputController::new(hub.client(), platform_events_tx));
        let latest_frame: Arc<OrderedMutex<Option<LatestUspFrame>>> = Arc::new(OrderedMutex::new(
            None,
            LockRank::LEAF,
            "MobileSpace::latest_frame",
        ));
        let latest_cursor: Arc<OrderedMutex<LatestUspCursor>> = Arc::new(OrderedMutex::new(
            LatestUspCursor::default(),
            LockRank::LEAF,
            "MobileSpace::latest_cursor",
        ));
        let active_stream_route: Arc<OrderedMutex<Option<String>>> = Arc::new(OrderedMutex::new(
            None,
            LockRank::LEAF,
            "MobileSpace::active_stream_route",
        ));
        let gpu = Arc::new(MobileGpuRegistration::new());

        let (tx, rx) = mpsc::unbounded_channel();
        #[cfg(test)]
        let test_tables = tables.clone();
        #[cfg(test)]
        let initial_node = node.clone();
        let peer_addrs_path = space.path().with_file_name("personal-peer-addrs-v1.json");
        let peer_addrs = load_peer_addrs(&peer_addrs_path);
        let live_targets: LiveTargets = Arc::new(OrderedMutex::new(
            Vec::new(),
            LockRank::SESSION_STATE,
            "MobileSpace::live_targets",
        ));
        let actor = Actor {
            local_fp,
            space: space.clone(),
            node,
            identity: identity.clone(),
            port: port.clone(),
            logs: Arc::clone(&logs),
            retry_listener: None,
            admissions: JoinSet::new(),
            hub,
            local,
            emit,
            tables,
            peers: HashMap::new(),
            live_targets: Arc::clone(&live_targets),
            peer_addrs_path,
            peer_addrs,
            pending: None,
            next: u64::from_le_bytes(seed) >> 12,
            offers: HashMap::new(),
            clipboard: None,
            nearby: Vec::new(),
            retries: HashMap::new(),
            lan_upgrade_retries: HashMap::new(),
            jobs: JoinSet::new(),
            pairing: false,
            relay_pair_target: None,
            was_joined,
            relay,
            relay_config_path,
            relay_secret_path,
            local_relay_config,
            local_relay_secret,
            relay_config,
            relay_secret,
            relay_workspace_synced,
            relay_discovered: Vec::new(),
            relay_status: WanRelayStatus::default(),
            wan_peers: HashMap::new(),
            last_probe: None,
            active_stream: None,
            pending_stream: None,
            pending_wake: None,
            deferred_p2p_ready: HashMap::new(),
            relay_busy_fps: HashSet::new(),
            active_file_transfer_fps: HashMap::new(),
            active_adaptive_display: None,
            app_foreground: true,
            view_only: false,
            away_desktop_notifications_enabled: false,
            suspended_stream: None,
            pending_network_change: None,
            last_network_epoch: 0,
            known_wol_macs: HashMap::new(),
            oneshot_clipboard_leases: HashMap::new(),
            next_oneshot_lease_id: 1,
            next_route_token: 1,
            latest_frame: Arc::clone(&latest_frame),
            latest_cursor: Arc::clone(&latest_cursor),
            active_stream_route: Arc::clone(&active_stream_route),
            _gpu: Arc::clone(&gpu),
            frame_seq: Arc::new(AtomicU64::new(0)),
            frame_callback,
            fast_input: Arc::clone(&fast_input),
            update: UpdateInfo {
                current: unbezel_proto::APP_VERSION.into(),
                channel: "stable".into(),
                available: None,
                stage: unbezel_proto::UpdateStage::Idle,
                installable: false,
                at_ms: now_ms(),
            },
            last: Value::Null,
        };
        tokio::spawn(actor.run(rx));
        Ok(Self {
            #[cfg(test)]
            tables: test_tables,
            #[cfg(test)]
            initial_node,
            identity,
            space,
            live_targets,
            logs,
            tx,
            port,
            latest_frame,
            latest_cursor,
            active_stream_route,
            gpu,
            fast_input,
        })
    }

    /// Returns the latest decoded RGBA8 USP frame without touching JSON.
    pub fn latest_usp_frame(&self) -> Option<LatestUspFrame> {
        self.latest_frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns the latest decoupled hardware cursor position, visibility, and RGBA8 shape from USP.
    pub fn latest_usp_cursor(&self) -> LatestUspCursor {
        self.latest_cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Resolves the numeric `route_token` for `route` so 120 Hz FFI input calls can avoid
    /// per-event UTF-8 string allocations.
    pub fn route_token_for(&self, route: &str) -> Option<u64> {
        self.fast_input.route_token_for(route)
    }

    /// Toggles live controllable <-> view-only mode; switching to view-only immediately releases
    /// every held key and mouse button.
    pub fn set_view_only(&self, view_only: bool) {
        self.fast_input.set_view_only(view_only);
        let _ = self
            .tx
            .send(ActorCmd::Json(Request::SetViewOnly { view_only }));
    }

    /// Returns whether mobile remote input is currently locked in view-only mode.
    pub fn is_view_only(&self) -> bool {
        self.fast_input.is_view_only()
    }

    /// Attaches a native iOS `CAMetalLayer`, Android `ANativeWindow` / `AndroidExternalOesWindow`,
    /// or `Headless` surface for zero-copy GPU presentation from the USP receiver worker.
    pub fn attach_video_surface(
        &self,
        surface: MobileNativeSurface,
        width: u32,
        height: u32,
        scale: f32,
    ) -> Result<()> {
        let mut guard = self
            .gpu
            .presenter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.attach_surface(surface, width, height, scale) {
            Ok(()) => {
                self.gpu.attached.store(true, Ordering::Release);
                Ok(())
            }
            Err(err) => {
                self.gpu.attached.store(false, Ordering::Release);
                Err(err.to_string())
            }
        }
    }

    /// Resizes the attached mobile GPU surface drawable/viewport cleanly on rotation or split-view.
    pub fn resize_video_surface(&self, width: u32, height: u32, scale: f32) -> Result<()> {
        let mut guard = self
            .gpu
            .presenter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .resize(width, height, scale)
            .map_err(|e| e.to_string())
    }

    /// Synchronously drains in-flight GPU work and detaches the native surface BEFORE returning,
    /// enforcing `MobileLifecycle.tla::NoGpuSubmitAfterDetach`.
    pub fn detach_video_surface_sync(&self) {
        self.gpu.detach_sync();
    }

    /// Returns whether a native mobile GPU surface is currently attached for zero-copy rendering.
    pub fn is_video_surface_attached(&self) -> bool {
        self.gpu.attached.load(Ordering::Acquire)
    }

    /// Updates GPU pinch-to-zoom, pan, and inline 2.2x magnifier uniforms for the attached surface.
    pub fn set_viewport_transform(&self, transform: ViewportTransform) {
        let mut guard = self
            .gpu
            .presenter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.set_viewport_transform(transform);
    }

    /// Feeds a host-observed hardware `VBlank` relative lead time (`delta_us` until next `VBlank`)
    /// and refresh period (microseconds) into the mobile `PlatformVsyncTracker` for closed-loop
    /// 60/120 Hz `VsyncPll` pacing aligned to [`unbezel_stream_hw::monotonic_now_us`].
    pub fn report_vblank(&self, delta_us: u64, period_us: u64) {
        self.gpu.vsync.report_vblank_delta(delta_us, period_us);
    }

    /// Returns the OpenGL ES `GL_TEXTURE_EXTERNAL_OES` texture name bound for Android
    /// `SurfaceTexture` (`0` when detached or on non-Android platforms).
    pub fn android_external_oes_texture_id(&self) -> u32 {
        self.gpu.android_oes_tex_id.load(Ordering::Acquire)
    }

    /// Updates the 4x4 column-major texture matrix obtained from Android
    /// `SurfaceTexture.getTransformMatrix` (lock-free; applied before the next GLES3 draw).
    pub fn set_android_oes_transform_matrix(&self, matrix: [f32; 16]) {
        for (dst, &val) in self.gpu.android_oes_matrix.iter().zip(matrix.iter()) {
            dst.store(val.to_bits(), Ordering::Relaxed);
        }
        self.gpu
            .android_oes_matrix_dirty
            .store(true, Ordering::Release);
    }

    /// Engages or releases `DeskEngine` relative pointer lock addressed by numeric `route_token`.
    pub fn set_remote_relative_pointer_lock_by_token(
        &self,
        route_token: u64,
        locked: bool,
    ) -> Result<()> {
        self.fast_input
            .set_relative_pointer_lock_by_token(route_token, locked)
    }

    /// Sends lease-governed Unicode/IME text (`ControlMessage::InputText`) to the active remote
    /// stream or controlled route without JSON round-trip.
    pub fn send_remote_input_text_active(&self, text: String) -> Result<()> {
        let stream_route = {
            self.active_stream_route
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        };
        let route = stream_route
            .or_else(|| self.fast_input.active_route())
            .ok_or_else(|| "当前没有活跃的远控设备".to_owned())?;
        self.fast_input.send_input_text(&route, text)
    }

    /// Engages or releases `DeskEngine` relative pointer lock for `route`.
    pub fn set_remote_relative_pointer_lock(
        &self,
        route: Option<&str>,
        locked: bool,
    ) -> Result<()> {
        self.fast_input.set_relative_pointer_lock(route, locked)
    }

    /// Hot-path UU-style relative pointer delta (`DatagramFrame::PointerDelta`) bypassing JSON.
    pub fn send_remote_pointer_delta(&self, route: &str, dx: f32, dy: f32) -> Result<()> {
        self.fast_input.send_pointer_delta(route, dx, dy)
    }

    /// Zero-allocation token-addressed UU-style relative pointer delta.
    pub fn send_remote_pointer_delta_by_token(
        &self,
        route_token: u64,
        dx: f32,
        dy: f32,
    ) -> Result<()> {
        self.fast_input
            .send_pointer_delta_by_token(route_token, dx, dy)
    }

    /// Hot-path UU-style mouse button press/release at current remote cursor position.
    pub fn send_remote_relative_mouse_button(
        &self,
        route: &str,
        button: MouseButton,
        down: bool,
    ) -> Result<()> {
        self.fast_input
            .send_relative_mouse_button(route, button, down)
    }

    /// Zero-allocation token-addressed UU-style mouse button press/release.
    pub fn send_remote_relative_mouse_button_by_token(
        &self,
        route_token: u64,
        button: MouseButton,
        down: bool,
    ) -> Result<()> {
        self.fast_input
            .send_relative_mouse_button_by_token(route_token, button, down)
    }

    /// Hot-path UU-style relative scroll at current remote cursor position.
    pub fn send_remote_relative_scroll(&self, route: &str, dx: f32, dy: f32) -> Result<()> {
        self.fast_input.send_relative_scroll(route, dx, dy)
    }

    /// Zero-allocation token-addressed UU-style relative scroll.
    pub fn send_remote_relative_scroll_by_token(
        &self,
        route_token: u64,
        dx: f32,
        dy: f32,
    ) -> Result<()> {
        self.fast_input
            .send_relative_scroll_by_token(route_token, dx, dy)
    }

    /// Zero-allocation token-addressed direct-touch normalized pointer move.
    pub fn send_remote_pointer_move_by_token(
        &self,
        route_token: u64,
        normalized_x: f32,
        normalized_y: f32,
    ) -> Result<()> {
        self.fast_input
            .send_pointer_move_by_token(route_token, normalized_x, normalized_y)
    }

    /// Zero-allocation token-addressed direct-touch mouse button event.
    pub fn send_remote_mouse_button_by_token(
        &self,
        route_token: u64,
        normalized_x: f32,
        normalized_y: f32,
        button: MouseButton,
        down: bool,
    ) -> Result<()> {
        self.fast_input.send_mouse_button_by_token(
            route_token,
            normalized_x,
            normalized_y,
            button,
            down,
        )
    }

    /// Zero-allocation token-addressed direct-touch scroll event.
    pub fn send_remote_scroll_by_token(
        &self,
        route_token: u64,
        normalized_x: f32,
        normalized_y: f32,
        dx: f32,
        dy: f32,
    ) -> Result<()> {
        self.fast_input
            .send_scroll_by_token(route_token, normalized_x, normalized_y, dx, dy)
    }

    /// Sends lease-governed Unicode/IME text (`ControlMessage::InputText`) on the hot input lane.
    pub fn send_remote_input_text(&self, route: &str, text: String) -> Result<()> {
        self.fast_input.send_input_text(route, text)
    }

    /// Notifies the mobile runtime of app foreground/background transitions.
    pub fn set_app_foreground(&self, foreground: bool) -> Result<()> {
        if !foreground {
            self.fast_input.release_all();
        }
        self.tx
            .send(ActorCmd::Json(Request::SetAppForeground { foreground }))
            .map_err(|_| "个人空间已停止".into())
    }

    /// Notifies the mobile runtime of an OS network interface change (Wi-Fi <-> 5G), debounced 300ms.
    pub fn notify_network_changed(&self, interface_epoch: u64) -> Result<()> {
        self.tx
            .send(ActorCmd::Json(Request::NetworkChanged { interface_epoch }))
            .map_err(|_| "个人空间已停止".into())
    }

    /// Clears the binary latest-frame slot (used when leaving viewer or switching targets).
    pub fn clear_latest_usp_frame(&self) {
        *self
            .latest_frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Engages or releases real-time remote input control (with optional hardware keyboard capture).
    pub fn set_remote_control(&self, route: Option<&str>, keyboard_capture: bool) -> Result<()> {
        self.fast_input.set_remote_control(route, keyboard_capture)
    }

    /// Hot-path normalized pointer move (`0.0..=1.0`) bypassing JSON serialization.
    pub fn send_remote_pointer_move(
        &self,
        route: &str,
        normalized_x: f32,
        normalized_y: f32,
    ) -> Result<()> {
        self.fast_input
            .send_pointer_move(route, normalized_x, normalized_y)
    }

    /// Hot-path normalized mouse button down/up bypassing JSON serialization.
    pub fn send_remote_mouse_button(
        &self,
        route: &str,
        normalized_x: f32,
        normalized_y: f32,
        button: MouseButton,
        down: bool,
    ) -> Result<()> {
        self.fast_input
            .send_mouse_button(route, normalized_x, normalized_y, button, down)
    }

    /// Hot-path normalized two-axis scroll bypassing JSON serialization.
    pub fn send_remote_scroll(
        &self,
        route: &str,
        normalized_x: f32,
        normalized_y: f32,
        dx: f32,
        dy: f32,
    ) -> Result<()> {
        self.fast_input
            .send_scroll(route, normalized_x, normalized_y, dx, dy)
    }

    /// Hot-path hardware keyboard key down/up bypassing JSON serialization.
    pub fn send_remote_key(&self, route: &str, code: KeyCode, down: bool) -> Result<()> {
        self.fast_input.send_key(route, code, down)
    }

    /// Hot-path system shortcut chord bypassing JSON serialization.
    pub fn send_remote_hotkey(
        &self,
        route: &str,
        modifiers: Vec<KeyCode>,
        key: KeyCode,
    ) -> Result<()> {
        self.fast_input.send_hotkey(route, modifiers, key)
    }

    /// Releases every held key and mouse button and clears remote focus control.
    pub fn release_all_remote_input(&self) -> Result<()> {
        self.fast_input.release_all();
        Ok(())
    }

    pub fn record_log(&self, level: &str, subsystem: &str, message: impl Into<String>) {
        self.logs.record(level, subsystem, message);
    }

    pub fn space(&self) -> PersonalSpace {
        self.space.clone()
    }

    pub fn identity(&self) -> NodeIdentity {
        self.identity.clone()
    }

    pub fn has_history(&self) -> bool {
        self.space.has_history()
    }

    pub fn info(&self) -> Value {
        json!({
            "port": self.port.load(Ordering::Relaxed),
            "protocol": PROTOCOL_VERSION, "history": self.has_history(),
        })
    }

    pub fn request(&self, raw: &str) -> Result<Value> {
        let command: Request = serde_json::from_str(raw).map_err(|e| e.to_string())?;
        self.tx
            .send(ActorCmd::Json(command))
            .map_err(|_| "个人空间已停止")?;
        Ok(json!({"ok":true}))
    }

    /// The phone was turned, folded, or its screen went on or off.
    pub fn set_screen(&self, display: DisplaySpec, active: bool) -> Result<()> {
        if !display.is_valid() {
            return Err("屏幕尺寸无效".into());
        }
        self.tx
            .send(ActorCmd::Screen { display, active })
            .map_err(|_| "个人空间已停止".into())
    }

    /// Sends an SMS verification code to currently connected Personal peers using pinned
    /// connection generations and bounded ordered-stream delivery acknowledgments.
    pub async fn push_otp_confirmed(
        &self,
        code: String,
        sender: Option<String>,
    ) -> Result<OtpDeliveryReport> {
        if code.is_empty() || code.len() > MAX_INLINE_CLIPBOARD_BYTES {
            return Err("验证码长度无效".into());
        }
        if !self.space.joined() || self.space.is_blocked() {
            return Ok(OtpDeliveryReport::default());
        }
        // Snapshot exact eligible `(device_id, conn_gen, fingerprint)` targets at request
        // acceptance time so a connection that replaces a peer while this command waits in
        // the actor queue cannot receive an earlier OTP.
        let targets: Vec<(DeviceId, u64, String)> = self
            .live_targets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(_, _, fp)| self.space.allows(fp))
            .cloned()
            .collect();
        if targets.is_empty() {
            let remaining_eligible = self
                .space
                .devices()
                .into_iter()
                .filter(|m| !m.paused)
                .count();
            return Ok(OtpDeliveryReport {
                confirmed_fps: Vec::new(),
                remaining_eligible,
            });
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        let expires_at = Instant::now() + Duration::from_secs(3);
        self.tx
            .send(ActorCmd::PushOtp {
                code,
                sender,
                targets,
                expires_at,
                reply: reply_tx,
            })
            .map_err(|_| "个人空间已停止")?;
        let confirmed_fps = timeout(Duration::from_millis(2200), reply_rx)
            .await
            .map_err(|_| "推送验证码超时".to_owned())?
            .map_err(|_| "个人空间已停止".to_owned())?
            .into_iter()
            .map(|fp| fp.to_ascii_lowercase())
            .collect::<Vec<_>>();
        let confirmed_set: HashSet<&str> = confirmed_fps.iter().map(String::as_str).collect();
        let remaining_eligible = self
            .space
            .devices()
            .into_iter()
            .filter(|m| {
                !m.paused && !confirmed_set.contains(m.fingerprint.to_ascii_lowercase().as_str())
            })
            .count();
        Ok(OtpDeliveryReport {
            confirmed_fps,
            remaining_eligible,
        })
    }

    /// Acquires an actor-owned per-fingerprint reservation for one-shot clipboard dialing.
    ///
    /// Fails closed (`Err`) if the actor cannot confirm ownership within 500 ms so one-shot
    /// fallback can never guess and displace a healthy live session. Dropping the returned guard
    /// releases all reserved fingerprints automatically.
    async fn acquire_oneshot_clipboard_lease(
        &self,
        fps: Vec<String>,
    ) -> std::result::Result<OneshotClipboardLease, ()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(ActorCmd::AcquireOneshotClipboardLease {
                fps,
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(());
        }
        let Ok(Ok((acquired, busy_or_live, lease_id))) =
            timeout(Duration::from_millis(500), reply_rx).await
        else {
            return Err(());
        };
        Ok(OneshotClipboardLease {
            acquired,
            busy_or_live,
            lease_id,
            tx: self.tx.clone(),
        })
    }

    /// Evicts a confirmed-dead live route (only if its generation still matches) so fallback /
    /// Bonjour discovery can recover a restarted desktop. Returns `Err` if the actor is busy.
    async fn evict_stale_clipboard_peer(
        &self,
        fp: &str,
        generation: u64,
    ) -> std::result::Result<bool, ()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(ActorCmd::EvictStaleClipboardPeer {
                fp: fp.to_ascii_lowercase(),
                generation,
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(());
        }
        timeout(Duration::from_millis(500), reply_rx)
            .await
            .map_err(|_| ())?
            .map_err(|_| ())
    }

    /// Pulls the freshest clipboard snapshot (image or text) across currently connected Personal
    /// Space desktop peers. Confirmed stale routes are probed and evicted so fallback discovery
    /// can recover them, while healthy non-responders stay protected in `live_fps`.
    #[allow(clippy::too_many_lines)]
    pub async fn fetch_desktop_clipboard<H: std::hash::BuildHasher>(
        &self,
        prefer: ClipboardPullPreference,
        known_digests: HashMap<String, String, H>,
        target_query: Option<String>,
        max_bytes: u64,
        overall_timeout: Duration,
    ) -> Result<DesktopClipboardFetchReport> {
        if !self.space.joined() || self.space.is_blocked() {
            return Ok(DesktopClipboardFetchReport {
                status: DesktopClipboardFetchStatus::Blocked,
                responded_fps: Vec::new(),
                live_fps: Vec::new(),
                remaining_eligible: 0,
            });
        }
        let eligible_fps =
            select_eligible_clipboard_member_fps(&self.space, target_query.as_deref());
        if eligible_fps.is_empty() {
            return Ok(DesktopClipboardFetchReport {
                status: DesktopClipboardFetchStatus::Offline,
                responded_fps: Vec::new(),
                live_fps: Vec::new(),
                remaining_eligible: 0,
            });
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCmd::SnapshotLiveClipboardPeers { reply: reply_tx })
            .map_err(|_| "个人空间已停止")?;
        let (hub_client, live_peers) = timeout(Duration::from_millis(800), reply_rx)
            .await
            .map_err(|_| "获取在线设备列表超时".to_owned())?
            .map_err(|_| "个人空间已停止".to_owned())?;

        let matching_live: Vec<(DeviceId, u64, String, String, Platform)> = live_peers
            .into_iter()
            .filter(|(_, _, fp, _, platform)| {
                is_desktop_platform(*platform) && eligible_fps.contains(fp) && self.space.allows(fp)
            })
            .collect();
        if matching_live.is_empty() {
            return Ok(DesktopClipboardFetchReport {
                status: DesktopClipboardFetchStatus::Offline,
                responded_fps: Vec::new(),
                live_fps: Vec::new(),
                remaining_eligible: eligible_fps.len(),
            });
        }

        let mut live_set: HashSet<String> = matching_live
            .iter()
            .map(|(_, _, fp, _, _)| fp.clone())
            .collect();

        let cap = if max_bytes == 0 {
            DEFAULT_CLIPBOARD_PULL_BYTES
        } else {
            max_bytes.clamp(1, MAX_CLIPBOARD_PULL_BYTES)
        };
        let deadline = Instant::now() + overall_timeout;
        let mut tasks = JoinSet::new();
        for (id, generation, fp, name, _platform) in matching_live {
            let client = hub_client.clone().for_connection(id.clone(), generation);
            let known = known_digests.get(&fp).cloned();
            let space_ref = self.clone();
            tasks.spawn(async move {
                let pull_budget = deadline.saturating_duration_since(Instant::now());
                let res = client
                    .pull_remote_clipboard(id.clone(), prefer, known, cap, pull_budget)
                    .await;
                if let Ok(outcome) = res {
                    return (
                        fp,
                        name,
                        Some((outcome, clipboard_monotonic_now_ms())),
                        false,
                    );
                }
                // Live pull timed out or failed: distinguish a healthy non-responder (keep
                // protected in `live_fps`) from a confirmed stale route (evict so fallback
                // discovery can recover a restarted desktop).
                let probe_budget = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(600));
                if probe_budget >= Duration::from_millis(120) {
                    let alive = client.probe_peer_control(id, probe_budget).await;
                    if !alive
                        && space_ref.evict_stale_clipboard_peer(&fp, generation).await == Ok(true)
                    {
                        return (fp, name, None, true);
                    }
                }
                (fp, name, None, false)
            });
        }

        let mut responded = Vec::new();
        let wait_limit = deadline + Duration::from_millis(700);
        while let Ok(Some(joined)) = timeout(
            wait_limit.saturating_duration_since(Instant::now()),
            tasks.join_next(),
        )
        .await
        {
            if let Ok((fp, name, outcome_opt, evicted)) = joined {
                if evicted {
                    live_set.remove(&fp);
                }
                if let Some((outcome, observed_now_ms)) = outcome_opt {
                    responded.push((fp, name, outcome, observed_now_ms));
                }
            }
        }
        tasks.abort_all();

        let mut live_fps: Vec<String> = live_set.iter().cloned().collect();
        live_fps.sort();
        let mut report = build_clipboard_fetch_report(&eligible_fps, &live_set, responded);
        report.live_fps = live_fps;
        Ok(report)
    }

    /// Sends an SMS verification code to all currently connected Personal peers using 1-RTT
    /// inline clipboard delivery (falling back to lazy offer for older peers).
    /// Returns the number of online Personal peers that confirmed receipt.
    pub async fn push_otp(&self, code: String, sender: Option<String>) -> Result<usize> {
        Ok(self
            .push_otp_confirmed(code, sender)
            .await?
            .confirmed_fps
            .len())
    }

    /// Sends a lightweight, metadata-only notification to currently connected `PersonalSpace`
    /// peers over the same capability-gated protocol as desktop nodes.
    ///
    /// Sanitizes and validates fields before forwarding; strictly in-memory (never persisted or
    /// logged verbatim).
    pub fn publish_device_notification(&self, notification: DeviceNotification) -> Result<()> {
        let sanitized = notification.sanitized().map_err(|e| e.to_string())?;
        if !self.space.joined() || self.space.is_blocked() {
            return Ok(());
        }
        self.tx
            .send(ActorCmd::PublishDeviceNotification {
                notification: sanitized,
                target: None,
            })
            .map_err(|_| "个人空间已停止".into())
    }

    /// Sends a notification dismissal to currently connected `PersonalSpace` peers.
    pub fn dismiss_device_notification(&self, dismiss: DeviceNotificationDismiss) -> Result<()> {
        let sanitized = dismiss.sanitized().map_err(|e| e.to_string())?;
        if !self.space.joined() || self.space.is_blocked() {
            return Ok(());
        }
        self.tx
            .send(ActorCmd::DismissDeviceNotification {
                dismiss: sanitized,
                target: None,
            })
            .map_err(|_| "个人空间已停止".into())
    }
}

struct Approval {
    token: u64,
    session: PeerSession,
    expires: Instant,
}
#[allow(clippy::struct_field_names)]
struct Route {
    id: DeviceId,
    name: String,
    input: bool,
    supports_input_text: bool,
    supports_wake_on_lan: bool,
    generation: u64,
    route_token: u64,
    key: String,
    connection_path: ConnectionPath,
    rtt_ms: f64,
    screen_off: bool,
    screen_locked: bool,
    monitor_count: usize,
    displays: Vec<RemoteDisplayInfo>,
    wol_mac_addrs: Vec<[u8; 6]>,
    privacy_curtain: Option<PrivacyCurtainState>,
    logical_width: f32,
    logical_height: f32,
    connected_at: Instant,
}
struct SuspendedStreamContext {
    fingerprint: String,
    request: UspStreamRequest,
    audio_muted: bool,
}
struct ActiveStreamState {
    request_id: u64,
    session_id: Option<u64>,
    route: String,
    fingerprint: String,
    device_id: DeviceId,
    generation: u64,
    request: UspStreamRequest,
    usp_retry_deadline: Option<Instant>,
    usp_retry_attempts: u32,
    audio_muted: bool,
    display_index: u32,
    first_frame_seen: bool,
    last_dims: (u32, u32, u32, u32),
}
struct PendingStreamConnect {
    fingerprint: String,
    request: UspStreamRequest,
    audio_muted: bool,
    expires_at: Instant,
}
struct PendingWake {
    fingerprint: String,
    route: Option<String>,
    open_stream: bool,
    waiting_for_connect: bool,
    wake_retry_deadline: Option<Instant>,
    next_retry_at: Option<Instant>,
    expires_at: Instant,
}
struct ActiveAdaptiveDisplay {
    device_id: DeviceId,
    generation: u64,
    display_index: u32,
}
struct Retry {
    next: Option<Instant>,
    failures: u32,
    addr: SocketAddr,
}
struct Offer {
    route: String,
    id: PayloadId,
}
struct ClipboardOfferState {
    route: String,
    id: PayloadId,
    auto_sync: bool,
    materialized: bool,
    bytes: u64,
    mimes: Vec<String>,
}
enum Job {
    Admission {
        manual: bool,
        dial: Option<String>,
        dial_addr: Option<SocketAddr>,
        lan_upgrade: bool,
        result: Box<Result<PeerSession>>,
    },
    StreamStart {
        request_id: u64,
        route: String,
        fingerprint: String,
        result: Result<u64>,
    },
    Reply {
        route: String,
        value: Value,
        file_transfer_fp: Option<String>,
    },
    ForegroundProbe {
        fingerprint: String,
        route: String,
        alive: bool,
    },
    RelayRebind {
        fingerprint: String,
        route: String,
        interface_epoch: u64,
        result: Result<()>,
    },
    WakeOnLan {
        target_fingerprint: String,
        result: Result<unbezel_proto::WakeOnLanResult>,
    },
}
struct Actor {
    local_fp: String,
    local: DeviceInfo,
    space: PersonalSpace,
    node: QuicNode,
    identity: NodeIdentity,
    port: Arc<AtomicU16>,
    logs: Arc<UnbezelLogStore>,
    retry_listener: Option<Instant>,
    admissions: JoinSet<Job>,
    hub: DeskHubHandle,
    emit: Emit,
    tables: Tables,
    peers: HashMap<String, Route>,
    live_targets: LiveTargets,
    peer_addrs_path: PathBuf,
    peer_addrs: HashMap<String, Vec<SocketAddr>>,
    pending: Option<Approval>,
    next: u64,
    nearby: Vec<Address>,
    retries: HashMap<String, Retry>,
    lan_upgrade_retries: HashMap<String, Retry>,
    jobs: JoinSet<Job>,
    pairing: bool,
    relay_pair_target: Option<String>,
    was_joined: bool,
    offers: HashMap<u64, (Offer, std::collections::HashSet<String>)>,
    clipboard: Option<ClipboardOfferState>,
    relay: WanRelayHandle,
    relay_config_path: PathBuf,
    relay_secret_path: PathBuf,
    local_relay_config: WanRelayConfig,
    local_relay_secret: WanRelaySecret,
    relay_config: WanRelayConfig,
    relay_secret: WanRelaySecret,
    relay_workspace_synced: bool,
    relay_discovered: Vec<WanDiscoveredPeer>,
    relay_status: WanRelayStatus,
    wan_peers: HashMap<String, WanPeerReachability>,
    last_probe: Option<RelayProbeReport>,
    active_stream: Option<ActiveStreamState>,
    pending_stream: Option<PendingStreamConnect>,
    pending_wake: Option<PendingWake>,
    deferred_p2p_ready: HashMap<String, (DeviceId, SocketAddr)>,
    relay_busy_fps: HashSet<String>,
    active_file_transfer_fps: HashMap<String, usize>,
    active_adaptive_display: Option<ActiveAdaptiveDisplay>,
    app_foreground: bool,
    view_only: bool,
    away_desktop_notifications_enabled: bool,
    suspended_stream: Option<SuspendedStreamContext>,
    pending_network_change: Option<(u64, Instant)>,
    last_network_epoch: u64,
    known_wol_macs: HashMap<String, Vec<[u8; 6]>>,
    /// Per-fingerprint reservations held by active one-shot clipboard pullers so normal
    /// reconnects/admissions and one-shot dials never race and hijack each other's QUIC session.
    oneshot_clipboard_leases: HashMap<String, u64>,
    next_oneshot_lease_id: u64,
    next_route_token: u64,
    latest_frame: Arc<OrderedMutex<Option<LatestUspFrame>>>,
    latest_cursor: Arc<OrderedMutex<LatestUspCursor>>,
    active_stream_route: Arc<OrderedMutex<Option<String>>>,
    _gpu: Arc<MobileGpuRegistration>,
    frame_seq: Arc<AtomicU64>,
    frame_callback: Option<UspFrameCallback>,
    fast_input: Arc<FastInputController>,
    update: UpdateInfo,
    last: Value,
}

impl Actor {
    fn set_screen(&mut self, display: DisplaySpec, active: bool) {
        let hub = self.hub.client();
        if self.local.display != display {
            self.local.display = display;
            let _ = hub.update_local_display(display);
        }
        let _ = hub.set_screen_active(active);
    }

    #[allow(clippy::too_many_lines)]
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<ActorCmd>) {
        let mut tick = time::interval(Duration::from_millis(400));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut space_watch = self.space.watch();
        let mut space_watch_open = true;
        let mut revision = self.space.revision();
        let mut reports = self.space.report_revision();
        let mut relay_rev = self.space.relay_revision();
        let mut expiry = time::interval(Duration::from_secs(30));
        expiry.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        self.report_update();
        self.tables.snapshot();
        self.snapshot();
        loop {
            tokio::select! {
                cmd = rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    match cmd {
                        ActorCmd::Json(request) => {
                            if let Err(error) = self.command(request) {
                                self.error(&error);
                            }
                        }
                        ActorCmd::Screen { display, active } => self.set_screen(display, active),
                        ActorCmd::PushOtp {
                            code,
                            sender,
                            targets,
                            expires_at,
                            reply,
                        } => {
                            if reply.is_closed()
                                || Instant::now() >= expires_at
                                || !self.space.joined()
                                || self.space.is_blocked()
                            {
                                let _ = reply.send(Vec::new());
                            } else {
                                let valid_targets: Vec<(DeviceId, u64, String)> = targets
                                    .into_iter()
                                    .filter(|(id, generation, fp)| {
                                        self.space.allows(fp)
                                            && self.peers.get(fp).is_some_and(|route| {
                                                route.id == *id && route.generation == *generation
                                            })
                                    })
                                    .collect();
                                if valid_targets.is_empty() {
                                    let _ = reply.send(Vec::new());
                                } else {
                                    self.clipboard = None;
                                    let _ = self.hub.send(HubCommand::PublishInlineClipboard {
                                        text: code,
                                        sensitive: true,
                                        label: sender,
                                        targets: Some(valid_targets),
                                        expires_at: Some(expires_at.into_std()),
                                        ack_reply: Some(reply),
                                    });
                                    self.snapshot();
                                }
                            }
                        }
                        ActorCmd::PublishDeviceNotification {
                            notification,
                            target,
                        } => {
                            let _ = self.send_device_notification(notification, target.as_deref());
                        }
                        ActorCmd::DismissDeviceNotification { dismiss, target } => {
                            let _ =
                                self.send_device_notification_dismiss(dismiss, target.as_deref());
                        }
                        ActorCmd::SnapshotLiveClipboardPeers { reply } => {
                            let devices: HashMap<String, Platform> = self
                                .space
                                .devices()
                                .into_iter()
                                .map(|d| (d.fingerprint.to_ascii_lowercase(), d.platform))
                                .collect();
                            let peers: Vec<(DeviceId, u64, String, String, Platform)> = self
                                .peers
                                .iter()
                                .filter_map(|(fp, route)| {
                                    let fp_lower = fp.to_ascii_lowercase();
                                    if !self.space.allows(&fp_lower) {
                                        return None;
                                    }
                                    let platform = devices
                                        .get(&fp_lower)
                                        .copied()
                                        .unwrap_or(Platform::Linux);
                                    Some((
                                        route.id.clone(),
                                        route.generation,
                                        fp_lower,
                                        route.name.clone(),
                                        platform,
                                    ))
                                })
                                .collect();
                            let _ = reply.send((self.hub.client(), peers));
                        }
                        ActorCmd::AcquireOneshotClipboardLease { fps, reply } => {
                            let lease_id = self.next_oneshot_lease_id;
                            self.next_oneshot_lease_id =
                                self.next_oneshot_lease_id.wrapping_add(1).max(1);
                            let mut acquired = HashSet::new();
                            let mut busy_or_live = HashSet::new();
                            for fp in fps {
                                let fp_lower = fp.to_ascii_lowercase();
                                let has_live = self
                                    .peers
                                    .keys()
                                    .any(|k| k.eq_ignore_ascii_case(&fp_lower));
                                let dial_inflight = self
                                    .retries
                                    .iter()
                                    .any(|(k, r)| k.eq_ignore_ascii_case(&fp_lower) && r.next.is_none());
                                let upgrade_inflight = self
                                    .lan_upgrade_retries
                                    .iter()
                                    .any(|(k, r)| k.eq_ignore_ascii_case(&fp_lower) && r.next.is_none());
                                let already_leased =
                                    self.oneshot_clipboard_leases.contains_key(&fp_lower);
                                if has_live || dial_inflight || upgrade_inflight || already_leased {
                                    busy_or_live.insert(fp_lower);
                                } else {
                                    self.oneshot_clipboard_leases
                                        .insert(fp_lower.clone(), lease_id);
                                    acquired.insert(fp_lower);
                                }
                            }
                            let _ = reply.send((acquired, busy_or_live, lease_id));
                        }
                        ActorCmd::ReleaseOneshotClipboardLease { lease_id } => {
                            self.oneshot_clipboard_leases
                                .retain(|_, active| *active != lease_id);
                        }
                        ActorCmd::EvictStaleClipboardPeer {
                            fp,
                            generation,
                            reply,
                        } => {
                            let fp_lower = fp.to_ascii_lowercase();
                            let existing_key = self
                                .peers
                                .keys()
                                .find(|k| k.eq_ignore_ascii_case(&fp_lower))
                                .cloned();
                            let evicted = if let Some(key) = existing_key {
                                if self
                                    .peers
                                    .get(&key)
                                    .is_some_and(|r| r.generation == generation)
                                {
                                    if let Some(removed) = self.peers.remove(&key) {
                                        let _ = self
                                            .relay
                                            .client
                                            .mark_peer_disconnected(fp_lower);
                                        let _ = self.hub.send(HubCommand::RemovePeer {
                                            device_id: removed.id,
                                        });
                                        self.snapshot();
                                    }
                                    true
                                } else {
                                    // Replaced by a newer live generation; do not evict.
                                    false
                                }
                            } else {
                                // Already gone from `peers`.
                                true
                            };
                            let _ = reply.send(evicted);
                        }
                    }
                }
                incoming = self.node.accept(), if self.retry_listener.is_none() => match incoming {
                    Ok(Some(session)) => self.accept(session),
                    Ok(None) if self.local.platform == unbezel_proto::Platform::Ios => {
                        // A closed socket must not terminate the actor that receives the next wake.
                        self.retry_listener = Some(Instant::now());
                    }
                    Ok(None) => break,
                    Err(_) => continue,
                },
                Some(note) = self.hub.notifications.recv() => self.note(note),
                Some(relay_event) = self.relay.events.recv() => self.handle_relay_event(relay_event),
                Some(Ok(job)) = self.admissions.join_next(), if !self.admissions.is_empty() => {
                    self.complete(job);
                }
                Some(result) = self.jobs.join_next(), if !self.jobs.is_empty() => {
                    if let Ok(job) = result {
                        self.complete(job);
                    }
                }
                _ = tick.tick() => self.tick(),
                _ = expiry.tick() => self.snapshot(),
                changed = space_watch.changed(), if space_watch_open => {
                    if !changed {
                        space_watch_open = false;
                    }
                }
            }
            if revision != self.space.revision() {
                revision = self.space.revision();
                relay_rev = self.space.relay_revision();
                let now_joined = self.space.joined();
                if self.was_joined && !now_joined {
                    self.purge_local_bootstrap_relay();
                }
                self.was_joined = now_joined;
                self.sync_effective_relay_from_space();
                self.report_update();
                self.reconcile();
            } else if relay_rev != self.space.relay_revision() {
                relay_rev = self.space.relay_revision();
                self.sync_effective_relay_from_space();
                self.snapshot();
            }
            if reports != self.space.report_revision() {
                reports = self.space.report_revision();
                self.snapshot();
            }
        }
        self.fast_input.release_all();
        self.restore_adaptive_display_if_active();
        self.admissions.abort_all();
        self.jobs.abort_all();
        self.node.close("mobile service stopped");
        self.relay.shutdown().await;
        let _ = self.hub.shutdown().await;
    }

    fn error(&self, message: &str) {
        (self.emit)(json!({"type":"personal","event":"error","message":message}));
    }

    fn announce_listener(&self) {
        (self.emit)(json!({
            "type":"personal","event":"listener","port":self.port.load(Ordering::Relaxed)
        }));
    }

    fn wake(&mut self, background_ms: u64) {
        self.nearby.clear();
        let has_stream_context = self.active_stream.is_some() || self.suspended_stream.is_some();
        if self.retry_listener.is_some()
            || (self.peers.is_empty() && self.pending.is_none() && !self.pairing)
        {
            self.renew_listener_preserving_stream(background_ms >= crate::hub::IDLE_TIMEOUT_MS);
            return;
        }
        // When a remote-desktop stream is active or suspended, abolish the crude 35s cliff:
        // always run a 1.5s control probe first so a healthy socket resumes in milliseconds.
        if has_stream_context {
            self.probe_active_or_suspended_peer();
            return;
        }
        if background_ms >= crate::hub::IDLE_TIMEOUT_MS {
            self.renew_listener_preserving_stream(true);
        } else {
            self.announce_listener();
        }
    }

    fn handle_app_foreground(&mut self, foreground: bool) {
        self.app_foreground = foreground;
        if !foreground {
            self.fast_input.release_all();
            if let Some(active) = self.active_stream.as_ref() {
                self.suspended_stream = Some(SuspendedStreamContext {
                    fingerprint: active.fingerprint.clone(),
                    request: active.request,
                    audio_muted: active.audio_muted,
                });
                self.stop_active_stream("app entered background");
            }
            return;
        }
        self.nearby.clear();
        if self.retry_listener.is_some() {
            self.renew_listener_preserving_stream(true);
            return;
        }
        if self.suspended_stream.is_some() || !self.peers.is_empty() {
            self.probe_active_or_suspended_peer();
        } else {
            self.announce_listener();
        }
    }

    fn probe_active_or_suspended_peer(&mut self) {
        let target_fp = self
            .suspended_stream
            .as_ref()
            .map(|s| s.fingerprint.clone())
            .or_else(|| self.active_stream.as_ref().map(|s| s.fingerprint.clone()))
            .or_else(|| self.peers.keys().next().map(|fp| fp.to_ascii_lowercase()));
        let Some(fp_lower) = target_fp else {
            self.announce_listener();
            return;
        };
        let Some((route_key, peer_id, generation)) = self
            .peers
            .iter()
            .find(|(fp, _)| fp.eq_ignore_ascii_case(&fp_lower))
            .map(|(_, r)| (r.key.clone(), r.id.clone(), r.generation))
        else {
            // Peer already disconnected while backgrounded: re-arm pending stream / reconnect fast.
            self.recover_suspended_stream_via_reconnect();
            return;
        };
        let client = self
            .hub
            .client()
            .for_connection(peer_id.clone(), generation);
        self.jobs.spawn(async move {
            let alive = client
                .probe_peer_control(peer_id, Duration::from_millis(1_500))
                .await;
            Job::ForegroundProbe {
                fingerprint: fp_lower,
                route: route_key,
                alive,
            }
        });
    }

    fn recover_suspended_stream_via_reconnect(&mut self) {
        let suspended = self.suspended_stream.take();
        self.renew_listener_preserving_stream(true);
        if let Some(ctx) = suspended {
            self.pending_stream = Some(PendingStreamConnect {
                fingerprint: ctx.fingerprint.clone(),
                request: ctx.request,
                audio_muted: ctx.audio_muted,
                expires_at: Instant::now() + Duration::from_secs(20),
            });
            if self.relay_config.enabled {
                let _ = self.relay.client.dial_peer(ctx.fingerprint, true);
            }
        }
    }

    fn handle_network_changed_debounced(&mut self, interface_epoch: u64) {
        self.last_network_epoch = interface_epoch;
        self.nearby.clear();
        // Prefer in-place 1-RTT UBRC UDP rebind for any active or suspended relayed peer so
        // Wi-Fi <-> 5G transitions survive without repeating TLS/PersonalSpace handshakes.
        let relayed_target = self
            .active_stream
            .as_ref()
            .map(|s| s.fingerprint.clone())
            .or_else(|| {
                self.suspended_stream
                    .as_ref()
                    .map(|s| s.fingerprint.clone())
            })
            .or_else(|| {
                self.peers
                    .iter()
                    .find(|(_, r)| r.connection_path.is_relay())
                    .map(|(fp, _)| fp.to_ascii_lowercase())
            });
        if let Some(fp_lower) = relayed_target
            && let Some((route_key, peer_id, generation)) = self
                .peers
                .iter()
                .find(|(fp, r)| fp.eq_ignore_ascii_case(&fp_lower) && r.connection_path.is_relay())
                .map(|(_, r)| (r.key.clone(), r.id.clone(), r.generation))
        {
            let client = self
                .hub
                .client()
                .for_connection(peer_id.clone(), generation);
            self.jobs.spawn(async move {
                let result = client
                    .rebind_peer_relay_udp(peer_id, Duration::from_millis(2_500))
                    .await;
                Job::RelayRebind {
                    fingerprint: fp_lower,
                    route: route_key,
                    interface_epoch,
                    result,
                }
            });
            return;
        }
        if self.peers.is_empty() {
            self.renew_listener_preserving_stream(true);
        } else {
            self.probe_active_or_suspended_peer();
        }
    }

    fn renew_listener_preserving_stream(&mut self, refresh_relay: bool) {
        if let Some(active) = self.active_stream.as_ref()
            && self.suspended_stream.is_none()
        {
            self.suspended_stream = Some(SuspendedStreamContext {
                fingerprint: active.fingerprint.clone(),
                request: active.request,
                audio_muted: active.audio_muted,
            });
        }
        self.renew_listener();
        if refresh_relay && self.relay_config.enabled {
            let _ = self.relay.client.reconnect_presence();
        }
    }

    fn renew_listener(&mut self) {
        // Bind first. The previous port must not be published if iOS invalidated
        // the sockets during suspension. Keep the hub, signed roster and tables.
        let (node, port) = match listen(&self.local, &self.identity) {
            Ok(bound) => bound,
            Err(error) => {
                self.retry_listener = Some(Instant::now() + Duration::from_secs(3));
                self.logs.record(
                    "warn",
                    "network",
                    format!("重新监听失败，稍后重试：{error}"),
                );
                return;
            }
        };
        self.node.close("mobile network resumed");
        self.node = node;
        self.retry_listener = None;
        self.port.store(port, Ordering::Relaxed);
        // Discard completed as well as pending handshakes from the old sockets.
        // File and screen requests still complete against their original routes.
        self.admissions = JoinSet::new();
        self.pending = None;
        self.pairing = false;
        self.relay_pair_target = None;
        self.retries.clear();
        self.lan_upgrade_retries.clear();
        self.stop_active_stream("network resumed");
        self.active_file_transfer_fps.clear();
        for (fp, route) in self.peers.drain() {
            let _ = self.relay.client.mark_peer_disconnected(fp);
            let _ = self.hub.send(HubCommand::RemovePeer {
                device_id: route.id,
            });
        }
        self.prune();
        self.logs
            .record("info", "network", format!("已重新监听 QUIC 端口 {port}"));
        self.announce_listener();
        self.snapshot();
    }

    fn report_update(&self) {
        if let Err(error) = self.space.publish_update(&self.update) {
            self.error(&error);
        }
    }

    fn updates(&self) -> Updates {
        self.space.updates(
            self.local.id.as_str(),
            self.local.platform,
            &self.update,
            now_ms(),
            |fp| self.peers.get(fp).map(|route| route.generation),
        )
    }

    fn install_updates(&self, targets: &[UpdateTarget]) -> Result<()> {
        let view = self.updates();
        let mut sent = 0;
        for row in view.confirmed(targets) {
            let Some(target) = &row.target else { continue };
            let Some(peer) = self.peers.get(&row.fingerprint) else {
                continue;
            };
            if !self.space.allows(&row.fingerprint) || peer.generation != target.generation {
                continue;
            }
            self.hub
                .client()
                .for_connection(peer.id.clone(), peer.generation)
                .trigger_remote_update(peer.id.clone(), target.request())?;
            sent += 1;
        }
        if sent != targets.len() {
            return Err("已跳过状态变化的设备，请重新检查".into());
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn snapshot(&mut self) {
        let mut devices = Vec::new();
        for member in self.space.devices() {
            let fp_lower = member.fingerprint.to_ascii_lowercase();
            let code = unbezel_transport::PeerFingerprint::from_hex(&member.fingerprint)
                .map(|p| p.short_code());
            let route = self
                .peers
                .get(&member.fingerprint)
                .filter(|_| !member.paused);
            let wan_state = (!member.paused)
                .then(|| self.wan_peers.get(&fp_lower))
                .flatten();
            let connection_path = route.map_or("", |r| connection_path_code(&r.connection_path));
            let rtt_ms = route.and_then(|r| {
                (r.rtt_ms.is_finite() && r.rtt_ms >= 0.0).then(|| (r.rtt_ms * 2.0).round() / 2.0)
            });
            let wan_reachable = !member.paused
                && (route.is_some_and(|r| r.connection_path.is_wan())
                    || wan_state.is_some_and(|w| {
                        matches!(
                            w.status,
                            WanPeerStatus::Reachable | WanPeerStatus::Connecting
                        )
                    }));
            let wan_connecting = !member.paused
                && (wan_state.is_some_and(|w| w.status == WanPeerStatus::Connecting)
                    || self
                        .pending_stream
                        .as_ref()
                        .is_some_and(|p| p.fingerprint == fp_lower));
            let wan_error = wan_state
                .filter(|w| w.status == WanPeerStatus::Failed)
                .and_then(|w| w.detail.clone());
            let streaming = self
                .active_stream
                .as_ref()
                .is_some_and(|s| s.fingerprint == fp_lower);
            let wol_macs: Vec<String> = route
                .map(|r| r.wol_mac_addrs.as_slice())
                .filter(|m| !m.is_empty())
                .or_else(|| self.known_wol_macs.get(&fp_lower).map(Vec::as_slice))
                .unwrap_or(&[])
                .iter()
                .map(|&m| format_mac_address(m))
                .collect();
            let displays = route.map_or_else(Vec::new, |r| r.displays.clone());
            devices.push(json!({
                "fingerprint": member.fingerprint,
                "code": code,
                "name": route.map_or(&member.name, |r| &r.name),
                "platform": member.platform,
                "paused": member.paused,
                "route": route.map(|r| &r.key),
                "route_token": route.map(|r| r.route_token),
                "input": route.is_some_and(|r| r.input),
                "supports_input_text": route.is_some_and(|r| r.supports_input_text),
                "supports_wake_on_lan": route.is_some_and(|r| r.supports_wake_on_lan),
                "wol_mac_addrs": wol_macs,
                "id": route.map(|r| &r.id),
                "connection_path": connection_path,
                "rtt_ms": rtt_ms,
                "wan_reachable": wan_reachable,
                "wan_connecting": wan_connecting,
                "wan_error": wan_error,
                "screen_off": route.is_some_and(|r| r.screen_off),
                "screen_locked": route.is_some_and(|r| r.screen_locked),
                "monitor_count": route.map_or(1, |r| r.monitor_count),
                "displays": displays,
                "privacy_curtain": route.and_then(|r| r.privacy_curtain.as_ref()),
                "streaming": streaming,
            }));
        }
        let pending = self.pending.as_ref().map(|p| {
            json!({
                "token": p.token, "name": p.session.remote_device().name,
                "code": p.session.remote_fingerprint().short_code(),
            })
        });
        let clip = self
            .clipboard
            .as_ref()
            .map(|o| format!("{}:{}", o.route, o.id.0));
        let clip_route = self.clipboard.as_ref().map(|o| &o.route);
        let clip_auto = self.clipboard.as_ref().is_some_and(|o| o.auto_sync);
        let clip_materialized = self.clipboard.as_ref().is_some_and(|o| o.materialized);
        let clip_bytes = self.clipboard.as_ref().map(|o| o.bytes);
        let clip_mimes = self.clipboard.as_ref().map(|o| &o.mimes);
        let updates = self.updates();
        let details = updates
            .devices
            .iter()
            .map(|row| {
                let mut line = row.version_line(if row.local { "本机" } else { &row.name });
                line.push_str(" · ");
                line.push_str(row.label());
                if row.paused {
                    line.push_str(" · 已暂停");
                } else if !row.online {
                    line.push_str(" · 离线");
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let last_probe = self.last_probe.as_ref().map(|p| {
            json!({
                "tls_ok": p.tls_ok,
                "auth_ok": p.auth_ok,
                "udp_ok": p.udp_ok,
                "tls_rtt_ms": p.tls_rtt_ms,
                "udp_rtt_ms": p.udp_rtt_ms,
                "error": p.error,
            })
        });
        let relay_snap = json!({
            "enabled": self.relay_config.enabled,
            "mode": self.relay_config.mode,
            "control_addr": self.relay_config.control_addr,
            "tls_sha256_pin": self.relay_config.tls_sha256_pin,
            "node_name": self.relay_config.node_name,
            "has_token": self.relay_secret.has_token(),
            "workspace_synced": self.relay_workspace_synced,
            "on_demand_only": self.relay_config.on_demand_only,
            "sync_clipboard_over_wan": self.relay_config.sync_clipboard_over_wan,
            "auto_upgrade_lan": self.relay_config.auto_upgrade_lan,
            "enable_p2p": self.relay_config.enable_p2p,
            "state": self.relay_status.state.as_str(),
            "tls_rtt_ms": self.relay_status.tls_rtt_ms,
            "udp_rtt_ms": self.relay_status.udp_rtt_ms,
            "error": self.relay_status.error,
            "online_peer_count": self.relay_status.online_peer_count,
            "last_probe": last_probe,
        });
        let value = json!({
            "type": "personal", "event": "roster",
            "updates": { "summary": updates.summary(), "details": details, "targets": updates.targets(),
                         "found": updates.found, "ready": updates.ready }, "members": devices,
            "joined": self.space.joined(), "history": self.space.has_history(),
            "blocked": self.space.is_blocked(), "pending": pending, "pairing": self.pairing,
            "remaining": self.space.pending_receipts().len(),
            "clipboard": clip,
            "clipboard_route": clip_route,
            "clipboard_auto": clip_auto,
            "clipboard_materialized": clip_materialized,
            "clipboard_bytes": clip_bytes,
            "clipboard_mimes": clip_mimes,
            "view_only": self.view_only,
            "app_foreground": self.app_foreground,
            "away_desktop_notifications": self.away_desktop_notifications_enabled,
            "relay": relay_snap,
            "relay_discovered": self.relay_discovered,
        });
        if value != self.last {
            (self.emit)(value.clone());
            self.last = value;
        }
    }

    fn accept(&mut self, session: PeerSession) {
        if session.table_only() {
            self.tables.attach(session);
            return;
        }
        match session.personal_link() {
            Some(PersonalLink::Resume) if self.space.has_history() => {
                let peer_fp = session.remote_fingerprint().full_hex().to_ascii_lowercase();
                if self.oneshot_clipboard_leases.contains_key(&peer_fp) {
                    session.close("oneshot clipboard pull in progress");
                    return;
                }
                self.admit(session, false);
            }
            Some(PersonalLink::Pair)
                if self.pending.is_none() && !self.pairing && !self.space.is_blocked() =>
            {
                self.next += 1;
                self.pending = Some(Approval {
                    token: self.next,
                    session,
                    expires: Instant::now() + Duration::from_secs(60),
                });
                self.snapshot();
            }
            _ => session.close("signed confirmation required or busy"),
        }
    }

    fn admit(&mut self, session: PeerSession, manual: bool) {
        let space = self.space.clone();
        let local = self.local.clone();
        self.pairing |= manual;
        self.admissions.spawn(async move {
            let result = admit(&local, &space, session).await;
            Job::Admission {
                manual,
                dial: None,
                dial_addr: None,
                lan_upgrade: false,
                result: Box::new(result),
            }
        });
    }

    fn dial(&mut self, addr: SocketAddr, expected: String, manual: bool) {
        self.dial_inner(addr, expected, manual, false);
    }

    fn dial_inner(&mut self, addr: SocketAddr, expected: String, manual: bool, lan_upgrade: bool) {
        let (node, local, space) = (self.node.clone(), self.local.clone(), self.space.clone());
        self.pairing |= manual;
        self.admissions.spawn(async move {
            let mode = if manual {
                PersonalLink::Pair
            } else {
                PersonalLink::Resume
            };
            let result = async {
                let session = timeout(Duration::from_secs(6), node.connect_personal(addr, mode))
                    .await
                    .map_err(|_| "连接超时，请确认两台设备都已升级")?
                    .map_err(|e| e.to_string())?;
                let fp = session.remote_fingerprint();
                let actual = if manual {
                    fp.short_code()
                } else {
                    fp.full_hex()
                };
                if !actual.eq_ignore_ascii_case(&expected) || session.personal_link() != Some(mode)
                {
                    session.close("identity changed");
                    return Err("设备身份已变化，请重新核对配对码".into());
                }
                admit(&local, &space, session).await
            }
            .await;
            Job::Admission {
                manual,
                dial: (!manual).then_some(expected),
                dial_addr: Some(addr),
                lan_upgrade,
                result: Box::new(result),
            }
        });
    }

    #[allow(clippy::too_many_lines)]
    fn complete(&mut self, job: Job) {
        match job {
            Job::Admission {
                manual,
                dial,
                dial_addr,
                lan_upgrade,
                result,
            } => {
                if manual {
                    self.pairing = false;
                }
                if let Some(fp) = dial {
                    let retry_map = if lan_upgrade {
                        &mut self.lan_upgrade_retries
                    } else {
                        &mut self.retries
                    };
                    if let Some(retry) = retry_map.get_mut(&fp) {
                        if let Err(error) = &*result
                            && matches!(retry.failures, 0 | 4)
                        {
                            self.logs.record(
                                "warn",
                                "network",
                                format!("自动重连 {} 失败：{error}", retry.addr),
                            );
                        }
                        let delay = (1_u64 << retry.failures.min(5)).min(30);
                        retry.next = Some(Instant::now() + Duration::from_secs(delay));
                        retry.failures = retry.failures.saturating_add(1);
                    }
                }
                match *result {
                    Ok(session)
                        if self.space.allows(&session.peer_key()) && !session.is_closed() =>
                    {
                        self.promote_or_consume_bootstrap_after_admit();
                        let peer_fp = session.peer_key();
                        if !manual
                            && self
                                .oneshot_clipboard_leases
                                .contains_key(&peer_fp.to_ascii_lowercase())
                        {
                            session.close("oneshot clipboard pull in progress");
                            return;
                        }
                        if lan_upgrade && self.peer_has_active_session(&peer_fp) {
                            session.close("deferred lan upgrade during active stream");
                            return;
                        }
                        if let Some(addr) = dial_addr {
                            self.record_peer_addr(&peer_fp, addr);
                        }
                        self.tables.attach(session.clone());
                        let _ = self.hub.send(HubCommand::AddPeer {
                            session,
                            preferred_edge: None,
                            origin_mm: None,
                        });
                    }
                    Ok(session) => session.close("admission expired"),
                    Err(e) if manual => self.error(&e),
                    Err(_) => {}
                }
                self.snapshot();
            }
            Job::StreamStart {
                request_id,
                route,
                fingerprint,
                result,
            } => {
                let matches = self
                    .active_stream
                    .as_ref()
                    .is_some_and(|s| s.request_id == request_id);
                if !matches {
                    if let Ok(sid) = result {
                        let _ = self.hub.client().stop_usp_stream(Some(sid), None);
                    }
                    return;
                }
                match result {
                    Ok(session_id) => {
                        if let Some(stream) = self.active_stream.as_mut() {
                            stream.session_id = Some(session_id);
                            stream.usp_retry_deadline = None;
                        }
                    }
                    Err(reason) => {
                        let now = Instant::now();
                        let should_retry = reason.contains("platform_unsupported")
                            && self.route(&route).is_ok()
                            && self
                                .active_stream
                                .as_ref()
                                .and_then(|s| s.usp_retry_deadline)
                                .is_some_and(|deadline| now < deadline);
                        if should_retry {
                            self.next += 1;
                            let next_request_id = self.next;
                            let Some(stream) = self.active_stream.as_mut() else {
                                return;
                            };
                            stream.request_id = next_request_id;
                            stream.usp_retry_attempts = stream.usp_retry_attempts.saturating_add(1);
                            let mut next_req = stream.request;
                            next_req.request_id = next_request_id;
                            let device_id = stream.device_id.clone();
                            let generation = stream.generation;
                            let attempt = stream.usp_retry_attempts;
                            let delay_ms = match attempt {
                                1 => 120,
                                2 => 200,
                                3 => 300,
                                _ => 400,
                            };
                            let remaining = stream
                                .usp_retry_deadline
                                .map_or(Duration::ZERO, |d| d.saturating_duration_since(now));
                            let sleep_dur = Duration::from_millis(delay_ms).min(remaining);
                            let client = self
                                .hub
                                .client()
                                .for_connection(device_id.clone(), generation);
                            let route_owned = route.clone();
                            let fp_owned = fingerprint.clone();
                            self.jobs.spawn(async move {
                                if !sleep_dur.is_zero() {
                                    time::sleep(sleep_dur).await;
                                }
                                let result =
                                    client.start_usp_stream(Some(device_id), next_req).await;
                                Job::StreamStart {
                                    request_id: next_request_id,
                                    route: route_owned,
                                    fingerprint: fp_owned,
                                    result,
                                }
                            });
                            return;
                        }
                        self.active_stream = None;
                        self.set_active_stream_route(None);
                        self.clear_latest_frame();
                        self.sync_relay_busy_peers();
                        self.flush_deferred_p2p_upgrades();
                        let still_online = self.route(&route).is_ok();
                        (self.emit)(json!({
                            "type": "personal",
                            "event": "stream_stopped",
                            "route": route,
                            "fingerprint": fingerprint,
                            "session_id": 0,
                            "reason": reason,
                            "is_error": true,
                            "fallback_png": still_online,
                        }));
                        self.snapshot();
                    }
                }
            }
            Job::Reply {
                route,
                value,
                file_transfer_fp,
            } => {
                if let Some(fp) = file_transfer_fp {
                    if let Some(count) = self.active_file_transfer_fps.get_mut(&fp) {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            self.active_file_transfer_fps.remove(&fp);
                        }
                    }
                    self.sync_relay_busy_peers();
                }
                if self.route(&route).is_ok() {
                    if value["event"] == "screen" && value["ok"] == true {
                        let lw = value["logical_width"].as_f64().unwrap_or(0.0) as f32;
                        let lh = value["logical_height"].as_f64().unwrap_or(0.0) as f32;
                        if lw > 0.0 && lh > 0.0 {
                            self.fast_input
                                .update_route_geometry(&route, lw, lh, 0.0, 0.0);
                        }
                    }
                    (self.emit)(value);
                } else if value["event"] == "sent" {
                    self.error("接收设备已断开，无法确认文件发送结果");
                }
            }
            Job::ForegroundProbe {
                fingerprint,
                route,
                alive,
            } => {
                if alive {
                    self.announce_listener();
                    if self
                        .suspended_stream
                        .as_ref()
                        .is_some_and(|s| s.fingerprint == fingerprint)
                        && self.active_stream.is_none()
                        && let Some(ctx) = self.suspended_stream.take()
                        && self.route(&route).is_ok()
                    {
                        let _ = self.start_stream_for_route(&route, ctx.request, ctx.audio_muted);
                    }
                    self.snapshot();
                } else {
                    self.recover_suspended_stream_via_reconnect();
                }
            }
            Job::RelayRebind {
                fingerprint,
                route,
                interface_epoch,
                result,
            } => {
                if interface_epoch < self.last_network_epoch {
                    return;
                }
                match result {
                    Ok(()) => {
                        self.logs.record(
                            "info",
                            "network",
                            format!("中继电路 UBRC 原地重绑成功（epoch={interface_epoch}）"),
                        );
                        (self.emit)(json!({
                            "type": "personal",
                            "event": "network_rebound",
                            "route": route,
                            "fingerprint": fingerprint,
                            "interface_epoch": interface_epoch,
                            "rebound_in_place": true,
                        }));
                        if self
                            .suspended_stream
                            .as_ref()
                            .is_some_and(|s| s.fingerprint == fingerprint)
                            && self.active_stream.is_none()
                            && let Some(ctx) = self.suspended_stream.take()
                            && self.route(&route).is_ok()
                        {
                            let _ =
                                self.start_stream_for_route(&route, ctx.request, ctx.audio_muted);
                        }
                    }
                    Err(err) => {
                        self.logs.record(
                            "warn",
                            "network",
                            format!("中继 UBRC 原地重绑失败，回退无缝重建电路：{err}"),
                        );
                        if let Some(active) = self.active_stream.as_ref()
                            && active.fingerprint == fingerprint
                        {
                            self.suspended_stream = Some(SuspendedStreamContext {
                                fingerprint: active.fingerprint.clone(),
                                request: active.request,
                                audio_muted: active.audio_muted,
                            });
                        }
                        self.recover_suspended_stream_via_reconnect();
                    }
                }
            }
            Job::WakeOnLan {
                target_fingerprint,
                result,
            } => match result {
                Ok(res) => {
                    (self.emit)(json!({
                        "type": "personal",
                        "event": "wol_result",
                        "target_fingerprint": target_fingerprint,
                        "ok": res.sent,
                        "proxy_device_id": res.proxy_device_id,
                        "message": res.error,
                    }));
                }
                Err(err) => {
                    (self.emit)(json!({
                        "type": "personal",
                        "event": "wol_result",
                        "target_fingerprint": target_fingerprint,
                        "ok": false,
                        "proxy_device_id": Value::Null,
                        "message": err,
                    }));
                }
            },
        }
    }

    #[allow(clippy::too_many_lines)]
    fn tick(&mut self) {
        if let Some((epoch, fire_at)) = self.pending_network_change
            && Instant::now() >= fire_at
        {
            self.pending_network_change = None;
            self.handle_network_changed_debounced(epoch);
        }
        if let Some(next) = self.retry_listener {
            if Instant::now() < next {
                return;
            }
            self.renew_listener();
            if self.retry_listener.is_some() {
                return;
            }
        }
        self.tables.tick(
            Some(&self.node),
            self.nearby.iter().map(|a| (a.code.as_str(), a.addr)),
        );
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.session.is_closed() || p.expires <= Instant::now())
        {
            if let Some(p) = self.pending.take() {
                p.session.close("approval expired");
            }
            self.snapshot();
        }
        if self
            .pending_stream
            .as_ref()
            .is_some_and(|p| p.expires_at <= Instant::now())
            && let Some(expired) = self.pending_stream.take()
        {
            (self.emit)(json!({
                "type": "personal",
                "event": "stream_stopped",
                "route": Value::Null,
                "fingerprint": expired.fingerprint,
                "session_id": 0,
                "reason": "连接工作区超时，请重试",
                "is_error": true,
                "fallback_png": false,
            }));
            self.snapshot();
        }
        let now_wake = Instant::now();
        if self
            .pending_wake
            .as_ref()
            .is_some_and(|w| w.expires_at <= now_wake)
            && let Some(expired) = self.pending_wake.take()
        {
            (self.emit)(json!({
                "type": "personal",
                "event": "wake_result",
                "route": expired.route,
                "fingerprint": expired.fingerprint,
                "ok": false,
                "awake": false,
                "screen_locked": false,
                "open_stream": false,
                "message": "唤醒远端屏幕超时，请在设备端亮屏后重试",
            }));
            self.snapshot();
        } else if let Some(wake) = self.pending_wake.as_mut()
            && !wake.waiting_for_connect
            && wake.next_retry_at.is_some_and(|t| t <= now_wake)
        {
            wake.next_retry_at = None;
            let fp = wake.fingerprint.clone();
            let open_stream = wake.open_stream;
            if let Some((device_id, generation)) = self
                .peers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&fp))
                .map(|(_, r)| (r.id.clone(), r.generation))
            {
                let _ = self
                    .hub
                    .client()
                    .for_connection(device_id.clone(), generation)
                    .wake_remote_display(device_id, open_stream);
            }
        }
        self.sync_relay_busy_peers();
        if !self.deferred_p2p_ready.is_empty() {
            self.flush_deferred_p2p_upgrades();
        }
        if !self.space.has_history() || self.space.is_blocked() {
            return;
        }
        let now = Instant::now();
        let pending = self.space.pending_receipts();
        let mut dials = Vec::new();
        let mut lan_upgrades = Vec::new();
        for candidate in &self.nearby {
            let Some(fp) = self.space.reconnect_candidate(&candidate.code) else {
                continue;
            };
            if let Some(existing) = self.peers.get(&fp) {
                if self.relay_config.auto_upgrade_lan
                    && existing.connection_path.is_wan()
                    && !self.peer_has_active_session(&fp)
                {
                    let retry = self.lan_upgrade_retries.entry(fp.clone()).or_insert(Retry {
                        next: Some(now),
                        failures: 0,
                        addr: candidate.addr,
                    });
                    if retry
                        .next
                        .is_some_and(|next| next <= now || retry.addr != candidate.addr)
                    {
                        if retry.addr != candidate.addr {
                            retry.failures = 0;
                            retry.addr = candidate.addr;
                        }
                        retry.next = None;
                        lan_upgrades.push((candidate.addr, fp));
                    }
                }
                continue;
            }
            if !self.space.joined() && !pending.contains(&fp) {
                continue;
            }
            // Give one endpoint the first attempt. One-way discovery must still
            // work, so the other endpoint dials after a short grace period.
            let grace = if self.local_fp < fp {
                Duration::ZERO
            } else {
                Duration::from_millis(700)
            };
            let retry = self.retries.entry(fp.clone()).or_insert(Retry {
                next: Some(now + grace),
                failures: 0,
                addr: candidate.addr,
            });
            if retry
                .next
                .is_some_and(|next| next <= now || retry.addr != candidate.addr)
            {
                if retry.addr != candidate.addr {
                    retry.failures = 0;
                    retry.addr = candidate.addr;
                }
                retry.next = None;
                dials.push((candidate.addr, fp));
            }
        }
        for (addr, fp) in dials {
            if self
                .oneshot_clipboard_leases
                .contains_key(&fp.to_ascii_lowercase())
            {
                if let Some(retry) = self.retries.get_mut(&fp) {
                    retry.next = Some(Instant::now() + Duration::from_secs(1));
                }
                continue;
            }
            self.dial(addr, fp, false);
        }
        for (addr, fp) in lan_upgrades {
            if self
                .oneshot_clipboard_leases
                .contains_key(&fp.to_ascii_lowercase())
            {
                if let Some(retry) = self.lan_upgrade_retries.get_mut(&fp) {
                    retry.next = Some(Instant::now() + Duration::from_secs(1));
                }
                continue;
            }
            self.dial_inner(addr, fp, false, true);
        }
    }

    fn reconcile(&mut self) {
        self.tables.reconcile();
        let _ = self.relay.client.sync_personal_roster();
        self.wan_peers.retain(|fp, _| self.space.allows(fp));
        self.peers.retain(|fp, peer| {
            if self.space.allows(fp) {
                return true;
            }
            let _ = self.relay.client.mark_peer_disconnected(fp.clone());
            if self.space.joined() || self.space.is_blocked() {
                let _ = self.hub.send(HubCommand::RemovePeer {
                    device_id: peer.id.clone(),
                });
            }
            false
        });
        if self
            .active_stream
            .as_ref()
            .is_some_and(|s| !self.space.allows(&s.fingerprint))
        {
            self.stop_active_stream("peer removed or paused");
        }
        self.prune_peer_addrs();
        self.prune();
        self.snapshot();
        self.tick();
    }

    fn record_peer_addr(&mut self, fp: &str, addr: SocketAddr) {
        if !self.space.allows(fp) {
            return;
        }
        let list = self.peer_addrs.entry(fp.to_owned()).or_default();
        if list.first() == Some(&addr) {
            return;
        }
        list.retain(|a| *a != addr);
        list.insert(0, addr);
        list.truncate(3);
        save_peer_addrs(&self.peer_addrs_path, &self.peer_addrs);
    }

    fn prune_peer_addrs(&mut self) {
        let before = self.peer_addrs.len();
        if self.space.joined() {
            self.peer_addrs.retain(|fp, _| self.space.allows(fp));
        } else {
            self.peer_addrs.clear();
        }
        if self.peer_addrs.len() != before {
            save_peer_addrs(&self.peer_addrs_path, &self.peer_addrs);
        }
    }

    fn prune(&mut self) {
        let online_route = |route: &str| self.peers.values().any(|r| r.key == route);
        self.offers
            .retain(|_, (offer, _)| online_route(&offer.route));
        self.clipboard = self.clipboard.take().filter(|c| online_route(&c.route));
        let snapshot: Vec<(DeviceId, u64, String)> = self
            .peers
            .iter()
            .filter(|(fp, _)| self.space.allows(fp))
            .map(|(fp, route)| (route.id.clone(), route.generation, fp.clone()))
            .collect();
        *self
            .live_targets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        let fast_routes: HashMap<String, FastRouteInfo> = self
            .peers
            .iter()
            .filter(|(fp, _)| self.space.allows(fp))
            .map(|(_, r)| {
                (
                    r.key.clone(),
                    FastRouteInfo {
                        route_token: r.route_token,
                        id: r.id.clone(),
                        generation: r.generation,
                        input: r.input,
                        supports_input_text: r.supports_input_text,
                        logical_width: r.logical_width,
                        logical_height: r.logical_height,
                        logical_origin_x: 0.0,
                        logical_origin_y: 0.0,
                    },
                )
            })
            .collect();
        self.fast_input.sync_routes(fast_routes);
    }

    fn route(&self, key: &str) -> Result<&Route> {
        self.peers
            .iter()
            .find(|(fp, r)| r.key == key && self.space.allows(fp))
            .map(|(_, route)| route)
            .ok_or_else(|| "目标已离线或已重新连接，请重新选择".into())
    }

    fn clear_latest_frame(&self) {
        *self
            .latest_frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .latest_cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = LatestUspCursor::default();
    }

    fn restore_adaptive_display_if_active(&mut self) {
        if let Some(active) = self.active_adaptive_display.take() {
            let _ = self
                .hub
                .client()
                .for_connection(active.device_id.clone(), active.generation)
                .set_remote_display_profile(
                    active.device_id,
                    active.display_index,
                    0,
                    0,
                    1.0,
                    true,
                );
        }
    }

    fn peer_has_active_session(&self, fp: &str) -> bool {
        let streaming = self
            .active_stream
            .as_ref()
            .is_some_and(|s| s.fingerprint.eq_ignore_ascii_case(fp));
        let controlling = self
            .peers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(fp))
            .is_some_and(|(_, r)| self.fast_input.is_controlling_peer(&r.id));
        streaming || controlling
    }

    fn sync_relay_busy_peers(&mut self) {
        let mut next_busy: HashSet<String> = HashSet::new();
        for fp in self.peers.keys() {
            if self.peer_has_active_session(fp) {
                next_busy.insert(fp.to_ascii_lowercase());
            }
        }
        if let Some(ref stream) = self.active_stream {
            next_busy.insert(stream.fingerprint.to_ascii_lowercase());
        }
        if let Some(ref pending) = self.pending_stream {
            next_busy.insert(pending.fingerprint.to_ascii_lowercase());
        }
        for (fp, &count) in &self.active_file_transfer_fps {
            if count > 0 {
                next_busy.insert(fp.clone());
            }
        }
        for fp in next_busy.difference(&self.relay_busy_fps) {
            let _ = self.relay.client.set_peer_busy(fp.clone(), true);
        }
        for fp in self.relay_busy_fps.difference(&next_busy) {
            let _ = self.relay.client.set_peer_busy(fp.clone(), false);
        }
        self.relay_busy_fps = next_busy;
    }

    fn flush_deferred_p2p_upgrades(&mut self) {
        let candidates: Vec<(String, DeviceId, SocketAddr)> = self
            .deferred_p2p_ready
            .iter()
            .filter(|(fp, _)| !self.peer_has_active_session(fp))
            .map(|(fp, (id, udp))| (fp.clone(), id.clone(), *udp))
            .collect();
        for (fp, peer_id, udp_addr) in candidates {
            self.deferred_p2p_ready.remove(&fp);
            if let Some(route) = self
                .peers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&fp))
                .map(|(_, r)| r)
                && matches!(route.connection_path, ConnectionPath::Relay { .. })
            {
                let _ = self.relay.client.notify_p2p_ready(peer_id, fp, udp_addr);
            }
        }
    }

    fn set_active_stream_route(&self, route: Option<String>) {
        *self
            .active_stream_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = route;
    }

    fn stop_active_stream(&mut self, reason: &str) {
        self.fast_input.release_all();
        self.restore_adaptive_display_if_active();
        self.clear_latest_frame();
        self.set_active_stream_route(None);
        if let Some(stream) = self.active_stream.take() {
            let _ = self
                .hub
                .client()
                .stop_usp_stream(stream.session_id, Some(reason.to_owned()));
            (self.emit)(json!({
                "type": "personal",
                "event": "stream_stopped",
                "route": stream.route,
                "fingerprint": stream.fingerprint,
                "session_id": stream.session_id.unwrap_or(0),
                "reason": reason,
                "is_error": false,
                "fallback_png": false,
            }));
        }
        if let Some(pending) = self.pending_stream.take() {
            (self.emit)(json!({
                "type": "personal",
                "event": "stream_stopped",
                "route": Value::Null,
                "fingerprint": pending.fingerprint,
                "session_id": 0,
                "reason": reason,
                "is_error": false,
                "fallback_png": false,
            }));
        }
        if self.pending_wake.as_ref().is_some_and(|w| w.open_stream) {
            self.pending_wake = None;
        }
        self.sync_relay_busy_peers();
        self.flush_deferred_p2p_upgrades();
    }

    fn start_stream_for_route(
        &mut self,
        route_key: &str,
        mut req: UspStreamRequest,
        initial_audio_muted: bool,
    ) -> Result<()> {
        let (fp, device_id, generation, screen_off, connected_at) = self
            .peers
            .iter()
            .find(|(fp, r)| r.key == route_key && self.space.allows(fp))
            .map(|(fp, r)| {
                (
                    fp.to_ascii_lowercase(),
                    r.id.clone(),
                    r.generation,
                    r.screen_off,
                    r.connected_at,
                )
            })
            .ok_or_else(|| "目标已离线或已重新连接，请重新选择".to_owned())?;

        self.stop_active_stream("switch target");
        self.next += 1;
        let request_id = self.next;
        req.request_id = request_id;
        let display_index = req.display_index;
        let audio_muted = if mobile_audio_playback_supported() && req.enable_audio {
            initial_audio_muted
        } else {
            true
        };
        let probe_window = connected_at + Duration::from_millis(2_500);
        let usp_retry_deadline = (Instant::now() < probe_window).then_some(probe_window);

        self.active_stream = Some(ActiveStreamState {
            request_id,
            session_id: None,
            route: route_key.to_owned(),
            fingerprint: fp.clone(),
            device_id: device_id.clone(),
            generation,
            request: req,
            usp_retry_deadline,
            usp_retry_attempts: 0,
            audio_muted,
            display_index,
            first_frame_seen: false,
            last_dims: (0, 0, 0, 0),
        });
        self.set_active_stream_route(Some(route_key.to_owned()));
        self.sync_relay_busy_peers();

        (self.emit)(json!({
            "type": "personal",
            "event": "stream_connecting",
            "fingerprint": fp,
            "route": route_key,
            "waking": screen_off,
        }));

        let client = self
            .hub
            .client()
            .for_connection(device_id.clone(), generation);
        if screen_off {
            let _ = client.wake_remote_display(device_id.clone(), true);
        }

        let route_owned = route_key.to_owned();
        self.jobs.spawn(async move {
            let result = client.start_usp_stream(Some(device_id), req).await;
            Job::StreamStart {
                request_id,
                route: route_owned,
                fingerprint: fp,
                result,
            }
        });
        Ok(())
    }

    fn apply_wan_peer_clipboard_policies(&self) {
        for route in self.peers.values() {
            if !route.connection_path.is_wan() {
                continue;
            }
            let mut policy = PeerAccessPolicy::for_relation(PeerRelation::Personal);
            policy.shared_table = false;
            let _ = self
                .hub
                .client()
                .for_connection(route.id.clone(), route.generation)
                .set_peer_policy(route.id.clone(), policy);
        }
    }

    fn sync_hub_relay_endpoint(&self) {
        let ep = if self.relay_config.enabled && self.relay_config.mode == "custom" {
            build_relay_endpoint(&self.relay_config, &self.relay_secret).ok()
        } else {
            None
        };
        let _ = self.hub.client().update_relay_endpoint(ep);
    }

    fn sync_effective_relay_from_space(&mut self) {
        if self.space.joined() && self.space.workspace_relay().is_some() {
            self.purge_local_bootstrap_relay();
        }
        let (next_cfg, next_secret, ws_synced) = effective_wan_relay_config(
            &self.space,
            &self.local_relay_config,
            &self.local_relay_secret,
        );
        let clip_changed =
            self.relay_config.sync_clipboard_over_wan != next_cfg.sync_clipboard_over_wan;
        let changed = self.relay_config != next_cfg
            || self.relay_secret != next_secret
            || self.relay_workspace_synced != ws_synced;
        self.relay_config = next_cfg;
        self.relay_secret = next_secret;
        self.relay_workspace_synced = ws_synced;
        if changed {
            let _ = self.relay.client.update_config(
                self.local_relay_config.clone(),
                Some(self.local_relay_secret.clone()),
            );
            self.sync_hub_relay_endpoint();
            if clip_changed {
                self.apply_wan_peer_clipboard_policies();
            }
        }
    }

    fn purge_local_bootstrap_relay(&mut self) {
        purge_local_bootstrap_relay_files(
            &mut self.local_relay_config,
            &mut self.local_relay_secret,
            &self.relay_config_path,
            &self.relay_secret_path,
        );
    }

    fn promote_or_consume_bootstrap_after_admit(&mut self) {
        if self.space.joined() {
            self.was_joined = true;
            if self.space.workspace_relay().is_some() {
                // Joined workspace already had an authoritative `WorkspaceRelayRecord` (ingested
                // during `admit()`'s `RelaySync`); discard unused local bootstrap credentials.
                self.purge_local_bootstrap_relay();
            } else if !self.space.is_initial_relay_sync_pending() {
                if let Some(seed) = local_relay_to_workspace_input(
                    &self.local_relay_config,
                    &self.local_relay_secret,
                ) {
                    match self.space.seed_workspace_relay_if_absent(seed) {
                        Ok(true) => self.purge_local_bootstrap_relay(),
                        Ok(false) if self.space.workspace_relay().is_some() => {
                            self.purge_local_bootstrap_relay();
                        }
                        Ok(false) => {}
                        Err(err) => {
                            self.logs.record(
                                "warn",
                                "wan_relay",
                                format!("升级保存工作空间跨网中继配置失败，已保留原凭据：{err}"),
                            );
                        }
                    }
                } else {
                    self.purge_local_bootstrap_relay();
                }
            }
        }
        self.sync_effective_relay_from_space();
    }

    #[allow(clippy::too_many_lines)]
    fn handle_relay_event(&mut self, event: WanRelayEvent) {
        match event {
            WanRelayEvent::StatusChanged(status) => {
                self.relay_status = status;
                self.sync_hub_relay_endpoint();
                self.snapshot();
            }
            WanRelayEvent::ReachabilityChanged(peers) => {
                self.wan_peers = peers
                    .into_iter()
                    .filter(|p| self.space.allows(&p.fingerprint))
                    .map(|p| (p.fingerprint.to_ascii_lowercase(), p))
                    .collect();
                self.snapshot();
            }
            WanRelayEvent::DiscoveredPeersChanged(peers) => {
                self.relay_discovered = peers;
                self.snapshot();
            }
            WanRelayEvent::IncomingPairRequest { session, .. } => {
                self.accept(*session);
            }
            WanRelayEvent::SessionEstablished {
                fingerprint,
                session,
                via_p2p,
                manual,
            } => {
                let fp = fingerprint.to_ascii_lowercase();
                if manual && self.relay_pair_target.as_deref() == Some(fp.as_str()) {
                    self.relay_pair_target = None;
                    self.pairing = false;
                }
                if !via_p2p {
                    self.promote_or_consume_bootstrap_after_admit();
                }
                if !self.space.allows(&fp) || session.is_closed() {
                    session.close("admission expired");
                    return;
                }
                let already_connected = self.peers.iter().any(|(k, _)| k.eq_ignore_ascii_case(&fp));
                if via_p2p && already_connected && self.peer_has_active_session(&fp) {
                    self.sync_relay_busy_peers();
                    if let Some((_, route)) =
                        self.peers.iter().find(|(k, _)| k.eq_ignore_ascii_case(&fp))
                        && let ConnectionPath::Relay { udp_addr, .. } = route.connection_path
                    {
                        self.deferred_p2p_ready
                            .entry(fp.clone())
                            .or_insert((route.id.clone(), udp_addr));
                    }
                    self.logs.record(
                        "info",
                        "wan_relay",
                        format!(
                            "当前存在活跃画面或远控会话，已延后 P2P 直连切换以避免中断: {}",
                            session.remote_device().name
                        ),
                    );
                    session.close("deferred p2p upgrade during active mobile stream");
                    return;
                }
                self.logs.record(
                    "info",
                    "wan_relay",
                    format!(
                        "跨网会话已建立（{}）: {}",
                        if via_p2p {
                            "P2P 直连"
                        } else {
                            "中继转发"
                        },
                        session.remote_device().name
                    ),
                );
                self.tables.attach((*session).clone());
                let _ = self.hub.send(HubCommand::AddPeer {
                    session: *session,
                    preferred_edge: None,
                    origin_mm: None,
                });
                self.snapshot();
            }
            WanRelayEvent::PairFailed {
                fingerprint,
                aborted,
                error,
            } => {
                let fp = fingerprint.to_ascii_lowercase();
                if self.relay_pair_target.is_none()
                    || self.relay_pair_target.as_deref() == Some(fp.as_str())
                {
                    self.relay_pair_target = None;
                    self.pairing = false;
                }
                if !aborted {
                    self.error(&error);
                }
                self.snapshot();
            }
            WanRelayEvent::DialFailed {
                fingerprint,
                manual,
                error,
            } => {
                let fp = fingerprint.to_ascii_lowercase();
                let mut handled = false;
                if self
                    .pending_stream
                    .as_ref()
                    .is_some_and(|p| p.fingerprint == fp)
                {
                    self.pending_stream = None;
                    handled = true;
                    (self.emit)(json!({
                        "type": "personal",
                        "event": "stream_stopped",
                        "route": Value::Null,
                        "fingerprint": fp,
                        "session_id": 0,
                        "reason": error,
                        "is_error": true,
                        "fallback_png": false,
                    }));
                }
                if self
                    .pending_wake
                    .as_ref()
                    .is_some_and(|w| w.fingerprint == fp)
                {
                    self.pending_wake = None;
                    handled = true;
                    (self.emit)(json!({
                        "type": "personal",
                        "event": "wake_result",
                        "route": Value::Null,
                        "fingerprint": fp,
                        "ok": false,
                        "awake": false,
                        "screen_locked": false,
                        "open_stream": false,
                        "message": error,
                    }));
                }
                if !handled && manual {
                    self.error(&error);
                }
                self.snapshot();
            }
            WanRelayEvent::P2pSignalOutbound { peer_id, signal } => {
                let _ = self.hub.client().send_wan_p2p_signal(peer_id, signal);
            }
            WanRelayEvent::P2pUpgradeFailed {
                fingerprint, error, ..
            } => {
                self.logs.record(
                    "info",
                    "wan_relay",
                    format!("P2P 直连升级未成功，保持中继连接 ({fingerprint}): {error}"),
                );
            }
            WanRelayEvent::P2pAttemptRecorded(record) => {
                let _ = self.hub.client().record_p2p_attempt(*record);
            }
            WanRelayEvent::ProbeFinished {
                matches_active,
                report,
            } => {
                self.last_probe = Some(report.clone());
                (self.emit)(json!({
                    "type": "personal",
                    "event": "relay_probe",
                    "matches_active": matches_active,
                    "report": {
                        "tls_ok": report.tls_ok,
                        "auth_ok": report.auth_ok,
                        "udp_ok": report.udp_ok,
                        "tls_rtt_ms": report.tls_rtt_ms,
                        "udp_rtt_ms": report.udp_rtt_ms,
                        "error": report.error,
                    }
                }));
                self.snapshot();
            }
        }
    }

    fn connected(&mut self, peer: crate::HubPeerSnapshot, generation: u64) {
        let fp = peer.fingerprint;
        if !self.space.allows(&fp) {
            return;
        }
        let fp_lower = fp.to_ascii_lowercase();
        self.retries.remove(&fp);
        if !peer.connection_path.is_wan() {
            self.lan_upgrade_retries.remove(&fp);
        }
        let _ = self
            .relay
            .client
            .mark_peer_connected(fp_lower.clone(), peer.connection_path.clone());
        let (lw, lh) = peer.monitors.first().map_or_else(
            || {
                let scale = peer.device.display.scale_factor.max(1.0);
                (
                    peer.device.display.pixel_width as f32 / scale,
                    peer.device.display.pixel_height as f32 / scale,
                )
            },
            |m| (m.width.max(1) as f32, m.height.max(1) as f32),
        );
        self.next += 1;
        let route_key = format!("{fp}/{}", self.next);
        let route_token = self.next_route_token;
        self.next_route_token = self.next_route_token.wrapping_add(1).max(1);
        let peer_id = peer.device.id.clone();
        let connected_at = Instant::now();
        if !peer.wol_mac_addrs.is_empty() {
            self.known_wol_macs
                .insert(fp_lower.clone(), peer.wol_mac_addrs.clone());
        }
        let displays = if peer.displays.is_empty() {
            RemoteDisplayInfo::from_display_and_monitors(&peer.device.display, &peer.monitors)
        } else {
            peer.displays
        };
        let monitor_count = displays.len().max(peer.monitors.len()).max(1);
        self.peers.insert(
            fp.clone(),
            Route {
                id: peer.device.id,
                generation,
                route_token,
                name: peer.device.name,
                input: peer.device.capabilities.input_inject,
                supports_input_text: peer.supports_input_text,
                supports_wake_on_lan: peer.supports_wake_on_lan,
                key: route_key.clone(),
                connection_path: peer.connection_path,
                rtt_ms: peer.rtt_ms,
                screen_off: peer.screen_off,
                screen_locked: false,
                monitor_count,
                displays,
                wol_mac_addrs: peer.wol_mac_addrs,
                privacy_curtain: None,
                logical_width: lw,
                logical_height: lh,
                connected_at,
            },
        );
        self.prune();

        if self.resume_pending_wake_on_connect(
            &fp_lower,
            &route_key,
            peer_id,
            generation,
            connected_at,
        ) {
            return;
        }
        self.resume_pending_stream_on_connect(&fp_lower, &route_key);
    }

    fn resume_pending_wake_on_connect(
        &mut self,
        fp_lower: &str,
        route_key: &str,
        peer_id: DeviceId,
        generation: u64,
        connected_at: Instant,
    ) -> bool {
        let matches = self
            .pending_wake
            .as_ref()
            .is_some_and(|w| w.waiting_for_connect && w.fingerprint == fp_lower);
        if !matches {
            return false;
        }
        let Some(wake) = self.pending_wake.as_mut() else {
            return false;
        };
        wake.waiting_for_connect = false;
        wake.route = Some(route_key.to_owned());
        wake.wake_retry_deadline = Some(connected_at + Duration::from_millis(2_500));
        wake.next_retry_at = None;
        wake.expires_at = connected_at + Duration::from_secs(12);
        let open_stream = wake.open_stream;
        if let Err(err) = self
            .hub
            .client()
            .for_connection(peer_id.clone(), generation)
            .wake_remote_display(peer_id, open_stream)
        {
            self.pending_wake = None;
            (self.emit)(json!({
                "type": "personal",
                "event": "wake_result",
                "route": route_key,
                "fingerprint": fp_lower,
                "ok": false,
                "awake": false,
                "screen_locked": false,
                "open_stream": false,
                "message": err,
            }));
        }
        true
    }

    fn resume_pending_stream_on_connect(&mut self, fp_lower: &str, route_key: &str) {
        if self
            .pending_stream
            .as_ref()
            .is_some_and(|p| p.fingerprint == fp_lower)
            && let Some(pending) = self.pending_stream.take()
            && let Err(err) =
                self.start_stream_for_route(route_key, pending.request, pending.audio_muted)
        {
            (self.emit)(json!({
                "type": "personal",
                "event": "stream_stopped",
                "route": route_key,
                "fingerprint": fp_lower,
                "session_id": 0,
                "reason": err,
                "is_error": true,
                "fallback_png": false,
            }));
        }
    }

    #[allow(clippy::too_many_lines)]
    fn note(&mut self, note: HubNotification) {
        match note {
            HubNotification::PersonalConnected { peer, generation } => {
                self.connected(peer, generation);
            }
            HubNotification::PeerDisconnected { device_id, .. } => {
                let removed_fps: Vec<String> = self
                    .peers
                    .iter()
                    .filter(|(_, r)| r.id == device_id)
                    .map(|(fp, _)| fp.to_ascii_lowercase())
                    .collect();
                self.peers.retain(|_, r| r.id != device_id);
                for fp in removed_fps {
                    self.deferred_p2p_ready.remove(&fp);
                    self.active_file_transfer_fps.remove(&fp);
                    let _ = self.relay.client.mark_peer_disconnected(fp);
                }
                if self
                    .active_stream
                    .as_ref()
                    .is_some_and(|s| s.device_id == device_id)
                {
                    self.stop_active_stream("peer disconnected");
                }
                if self
                    .active_adaptive_display
                    .as_ref()
                    .is_some_and(|a| a.device_id == device_id)
                {
                    self.active_adaptive_display = None;
                }
                self.sync_relay_busy_peers();
                self.prune();
            }
            HubNotification::LayoutChanged(peers) => {
                let mut changed = false;
                for peer in peers {
                    if let Some(route) = self.peers.get_mut(&peer.fingerprint) {
                        let next_displays = if peer.displays.is_empty() {
                            RemoteDisplayInfo::from_display_and_monitors(
                                &peer.device.display,
                                &peer.monitors,
                            )
                        } else {
                            peer.displays
                        };
                        let next_monitors = next_displays.len().max(peer.monitors.len()).max(1);
                        let rtt_changed = (route.rtt_ms - peer.rtt_ms).abs() >= 2.0;
                        let displays_changed = route.displays != next_displays;
                        if route.connection_path != peer.connection_path
                            || route.screen_off != peer.screen_off
                            || route.monitor_count != next_monitors
                            || displays_changed
                            || rtt_changed
                        {
                            route.connection_path = peer.connection_path;
                            route.screen_off = peer.screen_off;
                            route.monitor_count = next_monitors;
                            route.displays = next_displays;
                            route.rtt_ms = peer.rtt_ms;
                            changed = true;
                        }
                    }
                }
                if !changed {
                    return;
                }
            }
            HubNotification::WanP2pReady {
                peer_id,
                full_fingerprint_hex,
                ..
            } => {
                let fp = full_fingerprint_hex.to_ascii_lowercase();
                if let Some(route) = self
                    .peers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&fp))
                    .map(|(_, r)| r)
                    && let ConnectionPath::Relay { udp_addr, .. } = route.connection_path
                {
                    if self.peer_has_active_session(&fp) {
                        self.deferred_p2p_ready.insert(fp, (peer_id, udp_addr));
                    } else {
                        let _ = self.relay.client.notify_p2p_ready(peer_id, fp, udp_addr);
                    }
                }
                return;
            }
            HubNotification::WanP2pSignalReceived {
                from,
                full_fingerprint_hex,
                relay_udp_addr,
                supports_symmetric_v2,
                peer_observed_ip,
                symmetric_v2_secret,
                signal,
            } => {
                let fp = full_fingerprint_hex.to_ascii_lowercase();
                if let unbezel_proto::WanP2pSignal::Offer { attempt_id, .. } = &*signal
                    && self.peer_has_active_session(&fp)
                {
                    if let Some(udp_addr) = relay_udp_addr {
                        self.deferred_p2p_ready.insert(fp, (from.clone(), udp_addr));
                    }
                    let _ = self.hub.client().send_wan_p2p_signal(
                        from,
                        unbezel_proto::WanP2pSignal::Reject {
                            attempt_id: *attempt_id,
                            reason: "active mobile stream/control session".to_owned(),
                        },
                    );
                    return;
                }
                let _ = self.relay.client.handle_p2p_signal(
                    from,
                    full_fingerprint_hex,
                    relay_udp_addr,
                    supports_symmetric_v2,
                    peer_observed_ip,
                    symmetric_v2_secret,
                    *signal,
                );
                return;
            }
            HubNotification::UspStreamStarted {
                request_id,
                session_id,
                width,
                height,
                mode,
                ..
            } => {
                let Some(stream) = self.active_stream.as_mut() else {
                    return;
                };
                if stream.request_id != request_id && stream.session_id != Some(session_id) {
                    return;
                }
                stream.session_id = Some(session_id);
                stream.usp_retry_deadline = None;
                let route = stream.route.clone();
                let fp = stream.fingerprint.clone();
                let audio_muted = stream.audio_muted;
                let display_index = stream.display_index;
                let _ = self
                    .hub
                    .client()
                    .set_usp_audio_muted(Some(session_id), audio_muted);
                let mode_str = match mode {
                    crate::UspStreamMode::SharpDesktop => "sharp",
                    crate::UspStreamMode::UltraLowLatencyVideo => "video",
                    crate::UspStreamMode::HybridAdaptive => "hybrid",
                };
                (self.emit)(json!({
                    "type": "personal",
                    "event": "stream_started",
                    "route": route,
                    "fingerprint": fp,
                    "session_id": session_id,
                    "width": width,
                    "height": height,
                    "mode": mode_str,
                    "audio_supported": mobile_audio_playback_supported(),
                    "audio_muted": audio_muted,
                    "display_index": display_index,
                }));
            }
            HubNotification::UspStreamFrame(frame) => {
                let Some(stream) = self.active_stream.as_mut() else {
                    return;
                };
                if stream.request_id != frame.request_id
                    && stream.session_id != Some(frame.session_id)
                {
                    return;
                }
                stream.session_id = Some(frame.session_id);
                let route = stream.route.clone();
                let seq = self.frame_seq.fetch_add(1, Ordering::Relaxed) + 1;
                let logical_w = frame.logical_width.max(1);
                let logical_h = frame.logical_height.max(1);
                self.fast_input.update_route_geometry(
                    &route,
                    logical_w as f32,
                    logical_h as f32,
                    frame.logical_origin_x,
                    frame.logical_origin_y,
                );
                if !frame.rgba.is_empty() {
                    let latest = LatestUspFrame {
                        seq,
                        session_id: frame.session_id,
                        route: route.clone(),
                        frame_id: frame.frame_id,
                        width: frame.width,
                        height: frame.height,
                        logical_width: logical_w,
                        logical_height: logical_h,
                        display_index: frame.display_index,
                        logical_origin_x: frame.logical_origin_x,
                        logical_origin_y: frame.logical_origin_y,
                        rgba: Arc::clone(&frame.rgba),
                    };
                    *self
                        .latest_frame
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(latest.clone());
                    if let Some(ref cb) = self.frame_callback {
                        cb(&latest);
                    }
                }
                let dims = (frame.width, frame.height, logical_w, logical_h);
                if !stream.first_frame_seen || stream.last_dims != dims {
                    stream.first_frame_seen = true;
                    stream.last_dims = dims;
                    (self.emit)(json!({
                        "type": "personal",
                        "event": "stream_frame_meta",
                        "route": route,
                        "session_id": frame.session_id,
                        "frame_id": frame.frame_id,
                        "width": frame.width,
                        "height": frame.height,
                        "logical_width": logical_w,
                        "logical_height": logical_h,
                        "display_index": frame.display_index,
                    }));
                }
                return;
            }
            HubNotification::UspStreamCursor(cursor) => {
                // Mobile GPU presenter updates are already pushed synchronously at the receiver
                // worker (`receiver_pipeline.rs::handle_cursor_frame`); only refresh the queryable
                // `latest_cursor` metadata cache here to avoid redundant GPU cursor redraws.
                if self
                    .active_stream
                    .as_ref()
                    .is_some_and(|s| s.session_id == Some(cursor.session_id))
                {
                    let mut slot = self
                        .latest_cursor
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let preserve_shape = cursor.shape.is_none()
                        && slot.session_id == cursor.session_id
                        && slot.shape_id == cursor.shape_id
                        && slot.shape_id != 0;
                    slot.session_id = cursor.session_id;
                    slot.x = cursor.x;
                    slot.y = cursor.y;
                    slot.visible = cursor.visible;
                    slot.shape_id = cursor.shape_id;
                    if let Some(shape) = cursor.shape {
                        slot.hotspot_x = i32::from(shape.hotspot_x);
                        slot.hotspot_y = i32::from(shape.hotspot_y);
                        slot.width = u32::from(shape.width);
                        slot.height = u32::from(shape.height);
                        slot.rgba = shape.rgba;
                    } else if !preserve_shape {
                        slot.hotspot_x = 0;
                        slot.hotspot_y = 0;
                        slot.width = 0;
                        slot.height = 0;
                        slot.rgba = Arc::from([]);
                    }
                }
                return;
            }
            HubNotification::UspStreamTelemetry {
                request_id,
                telemetry,
                ..
            } => {
                let Some(stream) = self.active_stream.as_ref() else {
                    return;
                };
                if stream.request_id != request_id
                    && stream.session_id != Some(telemetry.session_id)
                {
                    return;
                }
                let rtt_ms = (telemetry.rtt_us as f32) / 1000.0;
                (self.emit)(json!({
                    "type": "personal",
                    "event": "stream_telemetry",
                    "route": stream.route,
                    "session_id": telemetry.session_id,
                    "fps": telemetry.fps,
                    "rtt_ms": rtt_ms,
                    "bitrate_kbps": telemetry.bitrate_kbps,
                    "transport": telemetry.transport_label(),
                    "mode": telemetry.mode_label,
                    "codec": telemetry.codec_label,
                    "audio_supported": mobile_audio_playback_supported(),
                    "audio_active": telemetry.audio_active && mobile_audio_playback_supported(),
                    "audio_muted": stream.audio_muted,
                }));
                return;
            }
            HubNotification::UspStreamFinalBytes { .. } => {
                return;
            }
            HubNotification::UspStreamStopped {
                request_id,
                session_id,
                reason,
                is_error,
                ..
            } => {
                let matches = self.active_stream.as_ref().is_some_and(|s| {
                    s.request_id == request_id
                        || (session_id != 0 && s.session_id == Some(session_id))
                });
                if !matches {
                    return;
                }
                if is_error
                    && session_id == 0
                    && reason.contains("platform_unsupported")
                    && self
                        .active_stream
                        .as_ref()
                        .and_then(|s| s.usp_retry_deadline)
                        .is_some_and(|deadline| Instant::now() < deadline)
                {
                    // Let `Job::StreamStart` retry while the async USP capability probe finishes.
                    return;
                }
                let stream = self.active_stream.take().expect("checked");
                self.set_active_stream_route(None);
                self.fast_input.release_all();
                self.restore_adaptive_display_if_active();
                self.clear_latest_frame();
                self.sync_relay_busy_peers();
                self.flush_deferred_p2p_upgrades();
                let still_online = self.route(&stream.route).is_ok();
                (self.emit)(json!({
                    "type": "personal",
                    "event": "stream_stopped",
                    "route": stream.route,
                    "fingerprint": stream.fingerprint,
                    "session_id": session_id,
                    "reason": reason,
                    "is_error": is_error,
                    "fallback_png": is_error && still_online,
                }));
            }
            HubNotification::WakeDisplayResult { device_id, result } => {
                let peer_info = self
                    .peers
                    .iter()
                    .find(|(_, r)| r.id == device_id)
                    .map(|(fp, r)| (fp.to_ascii_lowercase(), r.key.clone()));
                let Some((fp_lower, route_key)) = peer_info else {
                    return;
                };
                if !result.awake
                    && result
                        .error
                        .as_deref()
                        .is_some_and(|e| e.contains("platform_unsupported"))
                    && let Some(wake) = self.pending_wake.as_mut()
                    && wake.fingerprint == fp_lower
                    && wake
                        .wake_retry_deadline
                        .is_some_and(|deadline| Instant::now() < deadline)
                {
                    wake.next_retry_at = Some(Instant::now() + Duration::from_millis(200));
                    return;
                }
                let pending = self
                    .pending_wake
                    .as_ref()
                    .is_some_and(|w| w.fingerprint == fp_lower)
                    .then(|| self.pending_wake.take())
                    .flatten();
                let ok = result.awake && result.error.is_none();
                if let Some((_, route)) = self.peers.iter_mut().find(|(_, r)| r.id == device_id) {
                    if ok {
                        route.screen_off = false;
                    }
                    route.screen_locked = result.screen_locked;
                }
                let should_open_stream = ok && pending.as_ref().is_some_and(|w| w.open_stream);
                (self.emit)(json!({
                    "type": "personal",
                    "event": "wake_result",
                    "route": route_key,
                    "fingerprint": fp_lower,
                    "ok": ok,
                    "awake": result.awake,
                    "screen_locked": result.screen_locked,
                    "open_stream": should_open_stream,
                    "message": result.error,
                }));
                if should_open_stream {
                    let (req, initial_muted) = build_usp_request(None, None, None, None, None);
                    if let Err(err) = self.start_stream_for_route(&route_key, req, initial_muted) {
                        (self.emit)(json!({
                            "type": "personal",
                            "event": "stream_stopped",
                            "route": route_key,
                            "fingerprint": fp_lower,
                            "session_id": 0,
                            "reason": err,
                            "is_error": true,
                            "fallback_png": false,
                        }));
                    }
                }
                return;
            }
            HubNotification::DisplayProfileChanged {
                device_id,
                is_local,
                ack,
            } => {
                if !is_local && let Some(route) = self.peers.values().find(|r| r.id == device_id) {
                    if ack.restored {
                        self.active_adaptive_display = None;
                    }
                    (self.emit)(json!({
                        "type": "personal",
                        "event": "display_profile",
                        "route": route.key,
                        "ok": ack.applied,
                        "applied_width": ack.actual_width,
                        "applied_height": ack.actual_height,
                        "applied_scale_factor": ack.actual_scale_factor,
                        "restored": ack.restored,
                        "message": ack.error,
                    }));
                }
                return;
            }
            HubNotification::FilePasteStarted(_) => {}
            HubNotification::ClipboardOfferReceived(offer) => {
                let Some(route) = self.peers.values().find(|r| r.id == offer.source) else {
                    return;
                };
                let mimes = match &offer.kind {
                    PayloadKind::Clipboard { mime_types } => mime_types.clone(),
                    _ => Vec::new(),
                };
                let auto_sync = offer.total_bytes > 0
                    && offer.total_bytes <= DEFAULT_MOBILE_AUTO_CLIPBOARD_MAX_BYTES
                    && mimes.iter().any(|m| m == "text/plain");
                self.clipboard = Some(ClipboardOfferState {
                    route: route.key.clone(),
                    id: offer.id,
                    auto_sync,
                    materialized: false,
                    bytes: offer.total_bytes,
                    mimes,
                });
            }
            HubNotification::ClipboardMaterialized { offer_id, .. } => {
                if let Some(clip) = self.clipboard.as_mut()
                    && clip.id == offer_id
                {
                    clip.materialized = true;
                }
            }
            HubNotification::ClipboardInlineReceived {
                source,
                text,
                sensitive,
                label,
                materialized,
                ..
            } => {
                let Some(route) = self.peers.values().find(|r| r.id == source) else {
                    return;
                };
                let route_key = route.key.clone();
                // Inline delivery supersedes any earlier ordinary offer token.
                self.clipboard = None;
                (self.emit)(json!({
                    "type": "personal",
                    "event": "clipboard_inline",
                    "route": route_key,
                    "source": source,
                    "len": text.chars().count(),
                    "sensitive": sensitive,
                    "label": label,
                    "materialized": materialized,
                }));
            }
            HubNotification::PeerNotificationReceived { from, notification } => {
                if !self.space.joined() || self.space.is_blocked() {
                    return;
                }
                let Some((_, route)) = self
                    .peers
                    .iter()
                    .find(|(fp, r)| r.id == from && self.space.allows(fp))
                else {
                    return;
                };
                (self.emit)(json!({
                    "type": "personal",
                    "event": "device_notification",
                    "route": route.key,
                    "source": from,
                    "source_name": route.name,
                    "notification": notification,
                }));
                // Opt-in (default OFF) privacy-first away desktop -> mobile alert: strictly strips
                // message summary/body and only emits app metadata / task kind.
                if self.away_desktop_notifications_enabled {
                    let is_desktop = self
                        .space
                        .devices()
                        .into_iter()
                        .find(|d| {
                            d.fingerprint.eq_ignore_ascii_case(
                                self.peers
                                    .iter()
                                    .find(|(_, r)| r.id == from)
                                    .map_or("", |(fp, _)| fp.as_str()),
                            )
                        })
                        .is_some_and(|d| {
                            matches!(
                                d.platform,
                                Platform::MacOs | Platform::Windows | Platform::Linux
                            )
                        });
                    if is_desktop {
                        (self.emit)(json!({
                            "type": "personal",
                            "event": "away_desktop_notification",
                            "route": route.key,
                            "source": from,
                            "source_name": route.name,
                            "notification_id": notification.notification_id,
                            "app_id": notification.app_id,
                            "app_name": notification.app_name,
                            "kind": notification.kind,
                            "unread_count": notification.unread_count,
                            "timestamp_ms": notification.timestamp_ms,
                        }));
                    }
                }
                return;
            }
            HubNotification::PeerNotificationDismissed { from, dismiss } => {
                if !self.space.joined() || self.space.is_blocked() {
                    return;
                }
                let Some((_, route)) = self
                    .peers
                    .iter()
                    .find(|(fp, r)| r.id == from && self.space.allows(fp))
                else {
                    return;
                };
                (self.emit)(json!({
                    "type": "personal",
                    "event": "device_notification_dismiss",
                    "route": route.key,
                    "source": from,
                    "dismiss": dismiss,
                }));
                return;
            }
            HubNotification::ShelfParked(item) => {
                let Some(route) = self.peers.values().find(|r| r.id == item.offer.source) else {
                    return;
                };
                let PayloadKind::Files { entries } = item.offer.kind else {
                    return;
                };
                let Some(first) = entries.first() else { return };
                let remaining_paths: std::collections::HashSet<String> =
                    entries.iter().map(|e| e.relative_path.clone()).collect();
                let count = remaining_paths.len().max(1);
                self.next += 1;
                self.offers.insert(
                    self.next,
                    (
                        Offer {
                            route: route.key.clone(),
                            id: item.offer.id,
                        },
                        remaining_paths,
                    ),
                );
                (self.emit)(
                    json!({"type":"personal","event":"offer","token":self.next,"route":route.key,
                    "source":route.id,"name":first.relative_path,"bytes":item.offer.total_bytes,"count":count}),
                );
            }
            HubNotification::ShelfFileReceived {
                source,
                payload_id,
                relative_path,
                saved_path,
                bytes_transferred,
                blake3_hex,
                ..
            } => {
                let token = self
                    .offers
                    .iter()
                    .find(|(_, (o, _))| {
                        o.id == payload_id && self.route(&o.route).is_ok_and(|r| r.id == source)
                    })
                    .map(|(id, _)| *id);
                let mut remaining_count: Option<usize> = None;
                if let Some(token) = token
                    && let Some((_, remaining)) = self.offers.get_mut(&token)
                {
                    remaining.remove(&relative_path);
                    remaining_count = Some(remaining.len());
                    if remaining.is_empty() {
                        self.offers.remove(&token);
                    }
                }
                (self.emit)(
                    json!({"type":"personal","event":"file","token":token,"name":relative_path,
                    "path":saved_path,"bytes":bytes_transferred,"hash":blake3_hex,"remaining":remaining_count}),
                );
            }
            HubNotification::PersonalUpdateRequest {
                from,
                fingerprint,
                generation,
                request,
            } if request.check_only
                && self.space.allows(&fingerprint)
                && self
                    .peers
                    .get(&fingerprint)
                    .is_some_and(|p| p.id == from && p.generation == generation) =>
            {
                (self.emit)(json!({"type":"personal","event":"check_update"}));
            }
            HubNotification::BulkReceiveFailed {
                source,
                conn_gen,
                payload_id,
                error,
            } => {
                if let Some(pid) = payload_id
                    && let Some(route) = self
                        .peers
                        .values()
                        .find(|p| p.id == source && p.generation == conn_gen)
                    && let Some((token, _)) = self
                        .offers
                        .iter()
                        .find(|(_, (o, _))| o.id == pid && o.route == route.key)
                {
                    (self.emit)(json!({
                        "type": "personal",
                        "event": "bulk_failed",
                        "token": *token,
                        "route": route.key,
                        "message": error,
                    }));
                }
            }
            HubNotification::ShelfReceiveProgress {
                source,
                conn_gen,
                payload_id,
                bytes,
            } => {
                if let Some(route) = self
                    .peers
                    .values()
                    .find(|p| p.id == source && p.generation == conn_gen)
                    && let Some((token, _)) = self
                        .offers
                        .iter()
                        .find(|(_, (o, _))| o.id == payload_id && o.route == route.key)
                {
                    (self.emit)(json!({
                        "type": "personal",
                        "event": "shelf_progress",
                        "token": *token,
                        "bytes": bytes,
                    }));
                }
                return;
            }
            HubNotification::ControlBusy {
                target,
                holder,
                holder_label,
            } => {
                // Clear local FastInputController state without transmitting key/button releases
                // back to the remote host so the new lease holder is never disrupted.
                self.fast_input.clear_target_without_remote_release(&target);
                let route_key = self
                    .peers
                    .values()
                    .find(|r| r.id == target)
                    .map(|r| r.key.clone());
                (self.emit)(json!({
                    "type": "personal",
                    "event": "control_busy",
                    "route": route_key,
                    "target": target,
                    "holder": holder,
                    "holder_label": holder_label,
                    "evicted_by_host": holder == target,
                }));
            }
            HubNotification::ControlLeaseChanged(info) => {
                if info.holder.as_ref().is_some_and(|h| *h != self.local.id)
                    && let Some(active_id) =
                        self.active_stream.as_ref().map(|s| s.device_id.clone())
                {
                    self.fast_input
                        .clear_target_without_remote_release(&active_id);
                }
                (self.emit)(json!({
                    "type": "personal",
                    "event": "control_lease_changed",
                    "holder": info.holder,
                    "holder_label": info.holder_label,
                    "acquired_at_ms": info.acquired_at_ms,
                }));
            }
            HubNotification::PrivacyCurtainChanged {
                device_id,
                is_local,
                state,
            } => {
                let mut route_key = None;
                if !is_local
                    && let Some(route) = self.peers.values_mut().find(|r| r.id == device_id)
                {
                    route.privacy_curtain = Some(state.clone());
                    route_key = Some(route.key.clone());
                }
                (self.emit)(json!({
                    "type": "personal",
                    "event": "privacy_curtain",
                    "route": route_key,
                    "device_id": device_id,
                    "is_local": is_local,
                    "state": state,
                }));
            }
            HubNotification::HostControlStateChanged(status) => {
                (self.emit)(json!({
                    "type": "personal",
                    "event": "host_control_state",
                    "status": status,
                }));
            }
            HubNotification::RemoteInputFeedback {
                source,
                code,
                message,
            } => {
                let route_key = self
                    .peers
                    .values()
                    .find(|r| r.id == source)
                    .map(|r| r.key.clone());
                (self.emit)(json!({
                    "type": "personal",
                    "event": "input_feedback",
                    "route": route_key,
                    "source": source,
                    "code": code,
                    "message": message,
                }));
            }
            HubNotification::Warning(e) => self.error(&e),
            _ => return,
        }
        self.snapshot();
    }

    #[allow(clippy::too_many_lines)]
    fn command(&mut self, req: Request) -> Result<()> {
        match req {
            Request::ReportUpdate { mut info } => {
                // Mobile installation always requires local platform confirmation.
                info.installable = false;
                info.validate()?;
                self.update = info;
                self.report_update();
            }
            Request::InstallUpdates { targets } => self.install_updates(&targets)?,
            Request::Table { request } => self.tables.command(request, Some(self.node.clone())),
            Request::Nearby { peers } => {
                let mut known = Vec::new();
                for candidate in &peers {
                    if let Some(fp) = self.space.reconnect_candidate(&candidate.code) {
                        known.push((fp, candidate.addr));
                    }
                }
                for (fp, addr) in known {
                    self.record_peer_addr(&fp, addr);
                }
                self.nearby = peers;
                self.tick();
            }
            Request::Wake { background_ms } => self.wake(background_ms),
            Request::Refresh => {
                self.tables.snapshot();
                self.retries
                    .retain(|_, r| r.next.is_none() || r.failures == 0);
                self.last = Value::Null;
                self.tick();
            }
            Request::Pair {
                code,
                addr,
                relay_fingerprint,
            } => {
                if self.pairing || self.pending.is_some() {
                    return Err("请先完成当前配对".into());
                }
                let trimmed_code = code.trim();
                if self.space.is_blocked() || trimmed_code.is_empty() {
                    return Err("请先核对配对码和本机名册".into());
                }
                if let Some(addr) = addr {
                    self.dial(addr, trimmed_code.to_owned(), true);
                } else if let Some(raw_fp) = relay_fingerprint {
                    let fp_hex = raw_fp.trim().to_ascii_lowercase();
                    let Some(parsed) = PeerFingerprint::from_hex(&fp_hex) else {
                        return Err("无效的跨网设备指纹".into());
                    };
                    if !parsed.short_code().eq_ignore_ascii_case(trimmed_code) {
                        return Err("设备身份已变化，请重新核对配对码".into());
                    }
                    self.pairing = true;
                    self.relay_pair_target = Some(fp_hex.clone());
                    if let Err(err) = self.relay.client.pair_peer(fp_hex) {
                        self.relay_pair_target = None;
                        self.pairing = false;
                        return Err(err);
                    }
                } else {
                    return Err("缺少目标设备的局域网地址或同中继指纹".into());
                }
            }
            Request::Respond { token, accept } => {
                if !self.pending.as_ref().is_some_and(|p| {
                    p.token == token && p.expires > Instant::now() && !p.session.is_closed()
                }) {
                    return Err("配对请求已失效".into());
                }
                let p = self.pending.take().ok_or("配对请求已失效")?;
                if accept {
                    self.admit(p.session, true);
                } else {
                    p.session.close("declined");
                }
            }
            Request::Pause {
                fingerprint,
                paused,
            } => {
                self.space.set_paused(&fingerprint, paused)?;
                if let Some(r) = self.retries.get(&fingerprint)
                    && r.next.is_some()
                {
                    self.retries.remove(&fingerprint);
                }
            }
            Request::Remove { fingerprint } => {
                self.space.remove(&fingerprint)?;
                self.prune_peer_addrs();
            }
            Request::Leave => {
                self.space.leave()?;
                self.was_joined = false;
                self.purge_local_bootstrap_relay();
                self.prune_peer_addrs();
                self.sync_effective_relay_from_space();
            }
            Request::Retry => self.space.retry_save()?,
            Request::Permission {
                allow,
                file_read,
                file_write,
                command_exec,
                allowed_file_roots,
            } => {
                let policy = PermissionPolicy {
                    screenshot: allow,
                    input: allow && self.local.capabilities.input_inject,
                    clipboard: false,
                    file_read,
                    file_write,
                    command_exec,
                    allowed_file_roots,
                };
                self.hub.send(HubCommand::SetPermissionPolicy { policy })?;
            }
            Request::Publish { sequence } => {
                self.clipboard = None;
                match sequence {
                    Some(seq) => self
                        .hub
                        .send(HubCommand::PublishLocalClipboardIfSequence { sequence: seq })?,
                    None => self.hub.send(HubCommand::PublishLocalClipboardNow)?,
                }
            }
            Request::Paste { token } => {
                let offer = self
                    .clipboard
                    .as_ref()
                    .filter(|o| format!("{}:{}", o.route, o.id.0) == token)
                    .ok_or("剪贴板内容已变化")?;
                let route = self.route(&offer.route)?;
                self.hub
                    .client()
                    .for_connection(route.id.clone(), route.generation)
                    .send(HubCommand::PasteOffer {
                        source: route.id.clone(),
                        id: offer.id,
                    })?;
            }
            Request::Take { token } => {
                let res = (|| -> Result<()> {
                    let (offer, _) = self.offers.get(&token).ok_or("文件已接收或来源已离线")?;
                    let route = self.route(&offer.route)?;
                    self.hub
                        .client()
                        .for_connection(route.id.clone(), route.generation)
                        .send(HubCommand::TakeShelfItem {
                            from: Some(route.id.clone()),
                            payload_id: offer.id,
                        })
                })();
                if let Err(err) = res {
                    (self.emit)(json!({
                        "type": "personal",
                        "event": "error",
                        "token": token,
                        "message": err,
                    }));
                }
            }
            Request::SaveRelayConfig {
                enabled,
                mode,
                control_addr,
                tls_sha256_pin,
                node_name,
                bearer_token,
                clear_token,
                on_demand_only,
                sync_clipboard_over_wan,
                auto_upgrade_lan,
                enable_p2p,
            } => {
                let mut next_cfg = WanRelayConfig {
                    enabled,
                    mode,
                    control_addr,
                    tls_sha256_pin,
                    node_name,
                    on_demand_only,
                    sync_clipboard_over_wan,
                    auto_upgrade_lan,
                    enable_p2p,
                };
                next_cfg.normalize();

                if self.space.joined() {
                    let token_arg = bearer_token
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let ws_unchanged = token_arg.is_none()
                        && !clear_token
                        && match self.space.workspace_relay() {
                            Some(ws) => {
                                ws.enabled == next_cfg.enabled
                                    && ws.mode == next_cfg.mode
                                    && ws.control_addr == next_cfg.control_addr
                                    && ws
                                        .tls_sha256_pin
                                        .eq_ignore_ascii_case(&next_cfg.tls_sha256_pin)
                                    && ws.node_name == next_cfg.node_name
                                    && ws.enable_p2p == next_cfg.enable_p2p
                            }
                            None => {
                                !next_cfg.enabled
                                    && next_cfg.mode == "custom"
                                    && next_cfg.control_addr.is_empty()
                                    && next_cfg.tls_sha256_pin.is_empty()
                                    && next_cfg.node_name.is_empty()
                            }
                        };
                    if !ws_unchanged {
                        self.space.set_workspace_relay(WorkspaceRelayInput {
                            enabled: next_cfg.enabled,
                            mode: next_cfg.mode,
                            control_addr: next_cfg.control_addr,
                            tls_sha256_pin: next_cfg.tls_sha256_pin,
                            node_name: next_cfg.node_name,
                            enable_p2p: next_cfg.enable_p2p,
                            bearer_token: token_arg,
                            clear_token,
                        })?;
                    }
                    self.local_relay_config.on_demand_only = next_cfg.on_demand_only;
                    self.local_relay_config.sync_clipboard_over_wan =
                        next_cfg.sync_clipboard_over_wan;
                    self.local_relay_config.auto_upgrade_lan = next_cfg.auto_upgrade_lan;
                    if !ws_unchanged || !self.space.is_initial_relay_sync_pending() {
                        self.purge_local_bootstrap_relay();
                    }
                    self.local_relay_config
                        .save_to_path(&self.relay_config_path)?;
                    self.sync_effective_relay_from_space();
                } else {
                    let mut next_secret = self.local_relay_secret.clone();
                    if clear_token {
                        next_secret.set_token("")?;
                    } else if let Some(tok) = bearer_token.as_deref()
                        && !tok.trim().is_empty()
                    {
                        next_secret.set_token(tok)?;
                    }
                    next_cfg.save_to_path(&self.relay_config_path)?;
                    next_secret.save_to_path(&self.relay_secret_path)?;
                    self.local_relay_config = next_cfg;
                    self.local_relay_secret = next_secret;
                    self.sync_effective_relay_from_space();
                }
            }
            Request::ImportRelayUri { uri } => {
                let mut next_cfg = self.relay_config.clone();
                let mut next_secret = self.relay_secret.clone();
                apply_relay_uri(&mut next_cfg, &mut next_secret, &uri)
                    .map_err(|e| redact_relay_secret(&e, next_secret.token()))?;
                if self.space.joined() {
                    self.space.set_workspace_relay(WorkspaceRelayInput {
                        enabled: next_cfg.enabled,
                        mode: next_cfg.mode,
                        control_addr: next_cfg.control_addr,
                        tls_sha256_pin: next_cfg.tls_sha256_pin,
                        node_name: next_cfg.node_name,
                        enable_p2p: next_cfg.enable_p2p,
                        bearer_token: Some(next_secret.token().to_owned()),
                        clear_token: false,
                    })?;
                    self.purge_local_bootstrap_relay();
                    self.sync_effective_relay_from_space();
                } else {
                    next_cfg.save_to_path(&self.relay_config_path)?;
                    next_secret.save_to_path(&self.relay_secret_path)?;
                    self.local_relay_config = next_cfg;
                    self.local_relay_secret = next_secret;
                    self.sync_effective_relay_from_space();
                }
            }
            Request::ExportRelayUri => {
                let uri = format_relay_uri(&self.relay_config, &self.relay_secret)?;
                (self.emit)(json!({
                    "type": "personal",
                    "event": "relay_uri",
                    "uri": uri,
                }));
            }
            Request::TestRelayConnection {
                control_addr,
                tls_sha256_pin,
                bearer_token,
            } => {
                match build_relay_endpoint_for_probe(
                    &self.relay_config,
                    &self.relay_secret,
                    control_addr.as_deref(),
                    tls_sha256_pin.as_deref(),
                    bearer_token.as_deref(),
                ) {
                    Ok(ep) => {
                        let _ = self.relay.client.probe_endpoint(Some(ep));
                    }
                    Err(err) => {
                        let report = RelayProbeReport {
                            error: Some(err),
                            ..RelayProbeReport::default()
                        };
                        self.last_probe = Some(report.clone());
                        (self.emit)(json!({
                            "type": "personal",
                            "event": "relay_probe",
                            "matches_active": false,
                            "report": {
                                "tls_ok": report.tls_ok,
                                "auth_ok": report.auth_ok,
                                "udp_ok": report.udp_ok,
                                "tls_rtt_ms": report.tls_rtt_ms,
                                "udp_rtt_ms": report.udp_rtt_ms,
                                "error": report.error,
                            }
                        }));
                    }
                }
            }
            Request::ConnectWanPeer {
                fingerprint,
                open_stream,
                mode,
                max_width,
                target_fps,
                display_index,
                enable_audio,
            } => {
                let fp = fingerprint.trim().to_ascii_lowercase();
                if !self.space.allows(&fp) {
                    return Err("目标设备不在已启用的个人空间名册中".into());
                }
                let (req, initial_muted) = build_usp_request(
                    mode.as_deref(),
                    max_width,
                    target_fps,
                    display_index,
                    enable_audio,
                );
                if let Some(route_key) = self
                    .peers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&fp))
                    .map(|(_, r)| r.key.clone())
                {
                    if open_stream {
                        self.start_stream_for_route(&route_key, req, initial_muted)?;
                    }
                } else {
                    if open_stream {
                        self.stop_active_stream("connecting wan workspace");
                        self.pending_stream = Some(PendingStreamConnect {
                            fingerprint: fp.clone(),
                            request: req,
                            audio_muted: initial_muted,
                            expires_at: Instant::now() + Duration::from_secs(20),
                        });
                        (self.emit)(json!({
                            "type": "personal",
                            "event": "stream_connecting",
                            "fingerprint": fp,
                            "route": Value::Null,
                            "waking": false,
                        }));
                    }
                    self.relay.client.dial_peer(fp, true)?;
                }
            }
            Request::StartRemoteStream {
                target,
                mode,
                max_width,
                target_fps,
                display_index,
                enable_audio,
            } => {
                let (req, initial_muted) = build_usp_request(
                    mode.as_deref(),
                    max_width,
                    target_fps,
                    display_index,
                    enable_audio,
                );
                self.start_stream_for_route(&target, req, initial_muted)?;
            }
            Request::StopRemoteStream => {
                self.stop_active_stream("stopped by user");
            }
            Request::SetStreamAudioMuted { muted } => {
                if let Some(stream) = self.active_stream.as_mut() {
                    let effective_muted = if mobile_audio_playback_supported() {
                        muted
                    } else {
                        true
                    };
                    stream.audio_muted = effective_muted;
                    let _ = self
                        .hub
                        .client()
                        .set_usp_audio_muted(stream.session_id, effective_muted);
                }
            }
            Request::SetAdaptiveDisplay {
                target,
                enabled,
                width,
                height,
                scale_factor,
                display_index,
            } => {
                let route = self.route(&target)?;
                let device_id = route.id.clone();
                let generation = route.generation;
                if enabled {
                    self.active_adaptive_display = Some(ActiveAdaptiveDisplay {
                        device_id: device_id.clone(),
                        generation,
                        display_index,
                    });
                } else {
                    self.active_adaptive_display = None;
                }
                self.hub
                    .client()
                    .for_connection(device_id.clone(), generation)
                    .set_remote_display_profile(
                        device_id,
                        display_index,
                        width,
                        height,
                        scale_factor.max(1.0),
                        !enabled,
                    )?;
            }
            Request::WakeRemoteDisplay {
                target,
                open_stream,
            } => {
                let trimmed = target.trim();
                let online = self
                    .peers
                    .iter()
                    .find(|(fp, r)| {
                        self.space.allows(fp)
                            && (r.key == trimmed || fp.eq_ignore_ascii_case(trimmed))
                    })
                    .map(|(fp, r)| {
                        (
                            fp.to_ascii_lowercase(),
                            r.id.clone(),
                            r.generation,
                            r.key.clone(),
                            r.connected_at,
                        )
                    });
                if let Some((fp_lower, device_id, generation, route_key, connected_at)) = online {
                    let now = Instant::now();
                    let probe_window = connected_at + Duration::from_millis(2_500);
                    self.pending_wake = Some(PendingWake {
                        fingerprint: fp_lower.clone(),
                        route: Some(route_key.clone()),
                        open_stream,
                        waiting_for_connect: false,
                        wake_retry_deadline: (now < probe_window).then_some(probe_window),
                        next_retry_at: None,
                        expires_at: now + Duration::from_secs(12),
                    });
                    self.hub
                        .client()
                        .for_connection(device_id.clone(), generation)
                        .wake_remote_display(device_id, open_stream)?;
                    if open_stream {
                        (self.emit)(json!({
                            "type": "personal",
                            "event": "stream_connecting",
                            "fingerprint": fp_lower,
                            "route": route_key,
                            "waking": true,
                        }));
                    }
                } else {
                    let fp_lower = trimmed.to_ascii_lowercase();
                    let is_wan_target =
                        self.space.allows(&fp_lower) && self.wan_peers.contains_key(&fp_lower);
                    if !is_wan_target {
                        return Err("目标已离线或已重新连接，请重新选择".into());
                    }
                    if open_stream {
                        self.stop_active_stream("waking wan workspace");
                    }
                    self.pending_wake = Some(PendingWake {
                        fingerprint: fp_lower.clone(),
                        route: None,
                        open_stream,
                        waiting_for_connect: true,
                        wake_retry_deadline: None,
                        next_retry_at: None,
                        expires_at: Instant::now() + Duration::from_secs(20),
                    });
                    if open_stream {
                        (self.emit)(json!({
                            "type": "personal",
                            "event": "stream_connecting",
                            "fingerprint": fp_lower,
                            "route": Value::Null,
                            "waking": true,
                        }));
                    }
                    self.relay.client.dial_peer(fp_lower, true)?;
                }
            }
            Request::SwitchWorkspaceTarget {
                target,
                mode,
                max_width,
                target_fps,
                display_index,
                enable_audio,
            } => {
                let (req, initial_muted) = build_usp_request(
                    mode.as_deref(),
                    max_width,
                    target_fps,
                    display_index,
                    enable_audio,
                );
                let trimmed = target.trim();
                let online_route = self
                    .peers
                    .iter()
                    .find(|(fp, r)| {
                        self.space.allows(fp)
                            && (r.key == trimmed || fp.eq_ignore_ascii_case(trimmed))
                    })
                    .map(|(_, r)| r.key.clone());
                if let Some(route_key) = online_route {
                    self.start_stream_for_route(&route_key, req, initial_muted)?;
                } else {
                    let fp_lower = trimmed.to_ascii_lowercase();
                    let is_wan_target =
                        self.space.allows(&fp_lower) && self.wan_peers.contains_key(&fp_lower);
                    if !is_wan_target {
                        return Err("目标设备当前不可达".into());
                    }
                    self.stop_active_stream("switch workspace target");
                    self.pending_stream = Some(PendingStreamConnect {
                        fingerprint: fp_lower.clone(),
                        request: req,
                        audio_muted: initial_muted,
                        expires_at: Instant::now() + Duration::from_secs(20),
                    });
                    (self.emit)(json!({
                        "type": "personal",
                        "event": "stream_connecting",
                        "fingerprint": fp_lower,
                        "route": Value::Null,
                        "waking": false,
                    }));
                    self.relay.client.dial_peer(fp_lower, true)?;
                }
            }
            Request::SetRemoteControl {
                target,
                keyboard_capture,
            } => {
                let clearing = target.is_none();
                self.fast_input
                    .set_remote_control(target.as_deref(), keyboard_capture)?;
                if clearing {
                    self.flush_deferred_p2p_upgrades();
                }
            }
            Request::RemotePointerMove {
                target,
                normalized_x,
                normalized_y,
            } => {
                self.fast_input
                    .send_pointer_move(&target, normalized_x, normalized_y)?;
                return Ok(());
            }
            Request::RemoteMouseButton {
                target,
                normalized_x,
                normalized_y,
                button,
                down,
            } => {
                self.fast_input.send_mouse_button(
                    &target,
                    normalized_x,
                    normalized_y,
                    mouse_button_from_code(button),
                    down,
                )?;
                return Ok(());
            }
            Request::RemoteScrollAt {
                target,
                normalized_x,
                normalized_y,
                dx,
                dy,
            } => {
                self.fast_input
                    .send_scroll(&target, normalized_x, normalized_y, dx, dy)?;
                return Ok(());
            }
            Request::RemoteKey { target, code, down } => {
                let parsed = parse_key_code(&code).ok_or_else(|| format!("未知按键: {code}"))?;
                self.fast_input.send_key(&target, parsed, down)?;
                return Ok(());
            }
            Request::RemoteHotkey {
                target,
                modifiers,
                key,
            } => {
                let parsed_mods: Vec<KeyCode> =
                    modifiers.iter().filter_map(|m| parse_key_code(m)).collect();
                let parsed_key =
                    parse_key_code(&key).ok_or_else(|| format!("未知快捷键主按键: {key}"))?;
                self.fast_input
                    .send_hotkey(&target, parsed_mods, parsed_key)?;
                return Ok(());
            }
            Request::RemoteReleaseAllInput => {
                self.fast_input.release_all();
                self.flush_deferred_p2p_upgrades();
                return Ok(());
            }
            Request::PublishDeviceNotification {
                notification,
                target,
            } => {
                self.send_device_notification(notification, target.as_deref())?;
                return Ok(());
            }
            Request::DismissDeviceNotification { dismiss, target } => {
                self.send_device_notification_dismiss(dismiss, target.as_deref())?;
                return Ok(());
            }
            Request::SetPrivacyCurtain {
                target,
                mask_display,
                lock_on_disconnect,
            } => {
                let route = self.route(&target)?;
                let device_id = route.id.clone();
                let generation = route.generation;
                self.hub
                    .client()
                    .for_connection(device_id.clone(), generation)
                    .set_remote_privacy_curtain(
                        device_id,
                        PrivacyCurtainConfig {
                            mask_display,
                            lock_on_disconnect,
                        },
                    )?;
                return Ok(());
            }
            Request::SetViewOnly { view_only } => {
                self.view_only = view_only;
                self.fast_input.set_view_only(view_only);
                if view_only {
                    self.flush_deferred_p2p_upgrades();
                }
            }
            Request::SetAppForeground { foreground } => {
                self.handle_app_foreground(foreground);
            }
            Request::NetworkChanged { interface_epoch } => {
                self.pending_network_change =
                    Some((interface_epoch, Instant::now() + Duration::from_millis(300)));
                return Ok(());
            }
            Request::WakeOnLan {
                target_fingerprint,
                mac_address,
                broadcast_ipv4,
            } => {
                self.start_wake_on_lan(
                    &target_fingerprint,
                    mac_address.as_deref(),
                    broadcast_ipv4.as_deref(),
                )?;
                return Ok(());
            }
            Request::SetAwayDesktopNotifications { enabled } => {
                self.away_desktop_notifications_enabled = enabled;
            }
            Request::RemotePointerDelta { target, dx, dy } => {
                self.fast_input.send_pointer_delta(&target, dx, dy)?;
                return Ok(());
            }
            Request::RemoteRelativeMouseButton {
                target,
                button,
                down,
            } => {
                self.fast_input.send_relative_mouse_button(
                    &target,
                    mouse_button_from_code(button),
                    down,
                )?;
                return Ok(());
            }
            Request::RemoteRelativeScroll { target, dx, dy } => {
                self.fast_input.send_relative_scroll(&target, dx, dy)?;
                return Ok(());
            }
            Request::SetRemoteRelativeLock { target, locked } => {
                self.fast_input
                    .set_relative_pointer_lock(target.as_deref(), locked)?;
                return Ok(());
            }
            request => self.task(request)?,
        }
        self.snapshot();
        Ok(())
    }

    fn send_device_notification(
        &self,
        mut notification: DeviceNotification,
        target: Option<&str>,
    ) -> Result<()> {
        if !self.space.joined() || self.space.is_blocked() {
            return Ok(());
        }
        if notification.timestamp_ms == 0 {
            notification.timestamp_ms = now_ms();
        }
        notification.validate().map_err(|e| e.to_string())?;
        if let Some(route_key) = target.map(str::trim).filter(|s| !s.is_empty()) {
            let route = self.route(route_key)?;
            let _ = self
                .hub
                .client()
                .for_connection(route.id.clone(), route.generation)
                .publish_device_notification(notification, Some(route.id.clone()));
            return Ok(());
        }
        for (fp, route) in &self.peers {
            if !self.space.allows(fp) {
                continue;
            }
            let _ = self
                .hub
                .client()
                .for_connection(route.id.clone(), route.generation)
                .publish_device_notification(notification.clone(), Some(route.id.clone()));
        }
        Ok(())
    }

    fn send_device_notification_dismiss(
        &self,
        mut dismiss: DeviceNotificationDismiss,
        target: Option<&str>,
    ) -> Result<()> {
        if !self.space.joined() || self.space.is_blocked() {
            return Ok(());
        }
        if dismiss.timestamp_ms == 0 {
            dismiss.timestamp_ms = now_ms();
        }
        dismiss.validate().map_err(|e| e.to_string())?;
        if let Some(route_key) = target.map(str::trim).filter(|s| !s.is_empty()) {
            let route = self.route(route_key)?;
            let _ = self
                .hub
                .client()
                .for_connection(route.id.clone(), route.generation)
                .dismiss_device_notification(dismiss, Some(route.id.clone()));
            return Ok(());
        }
        for (fp, route) in &self.peers {
            if !self.space.allows(fp) {
                continue;
            }
            let _ = self
                .hub
                .client()
                .for_connection(route.id.clone(), route.generation)
                .dismiss_device_notification(dismiss.clone(), Some(route.id.clone()));
        }
        Ok(())
    }

    fn task(&mut self, request: Request) -> Result<()> {
        let key = match &request {
            Request::File { target, .. }
            | Request::Screen { target, .. }
            | Request::Click { target, .. }
            | Request::Scroll { target, .. }
            | Request::Text { target, .. } => target.clone(),
            _ => return Err("未知设备操作".into()),
        };
        let route = self.route(&key)?;
        if !route.input && !matches!(request, Request::File { .. } | Request::Screen { .. }) {
            return Err("目标设备仅支持查看画面".into());
        }
        // Prefer lease-governed `ControlMessage::InputText` over legacy `AgentAction::Keyboard(TypeText)`
        // whenever the remote host negotiated `ControlCapabilities::INPUT_TEXT`, removing the
        // dependency on `allow_agent` and enforcing ControlLease generation checks.
        if let Request::Text { target, text } = &request {
            if self.view_only {
                return Err("当前处于仅查看模式".into());
            }
            if route.supports_input_text {
                self.fast_input.send_input_text(target, text.clone())?;
                (self.emit)(json!({
                    "type": "personal",
                    "event": "input",
                    "route": key,
                    "ok": true,
                }));
                return Ok(());
            }
        }
        let id = route.id.clone();
        let generation = route.generation;
        let file_transfer_fp = if matches!(request, Request::File { .. }) {
            let fp = self
                .peers
                .iter()
                .find(|(_, r)| r.key == key)
                .map(|(fp, _)| fp.to_ascii_lowercase());
            if let Some(ref fp_lower) = fp {
                *self
                    .active_file_transfer_fps
                    .entry(fp_lower.clone())
                    .or_insert(0) += 1;
                self.sync_relay_busy_peers();
            }
            fp
        } else {
            None
        };
        let client = self.hub.client().for_connection(id.clone(), generation);
        self.jobs.spawn(async move {
            let mut value = match request {
                Request::File { path, .. } => {
                    let result = client.send_files_to_peer(id, Edge::Top, vec![path]).await;
                    json!({"event":"sent", "ok":result.is_ok(), "message":result.err()})
                }
                Request::Screen { request, .. } => {
                    let req = ScreenCaptureRequest {
                        request_id: 0,
                        region: None,
                        max_width: Some(1280),
                        format: ImageFormat::Png,
                    };
                    let result = client.capture_remote_screen(id, req).await;
                    let mut event = mobile_link::screenshot_event(result, request);
                    event["event"] = json!("screen");
                    event
                }
                command => {
                    let action = match command {
                        Request::Click {
                            x,
                            y,
                            button,
                            count,
                            ..
                        } => mobile_link::pointer_click_action(x, y, button, count),
                        Request::Scroll { dx, dy, .. } => {
                            mobile_link::pointer_scroll_action(dx, dy)
                        }
                        Request::Text { text, .. } => mobile_link::keyboard_type_text_action(text),
                        _ => unreachable!(),
                    };
                    let mut event =
                        mobile_link::action_event(client.exec_remote_action(id, action).await);
                    event["event"] = json!("input");
                    event
                }
            };
            value["type"] = json!("personal");
            value["route"] = json!(key);
            Job::Reply {
                route: key,
                value,
                file_transfer_fp,
            }
        });
        Ok(())
    }

    fn start_wake_on_lan(
        &mut self,
        target_fingerprint: &str,
        mac_address: Option<&str>,
        broadcast_ipv4: Option<&str>,
    ) -> Result<()> {
        let fp_lower = target_fingerprint.trim().to_ascii_lowercase();
        if !self.space.allows(&fp_lower) {
            return Err("安全拒绝：仅允许唤醒当前个人空间内未暂停的设备".into());
        }
        let mac = if let Some(raw) = mac_address {
            parse_mac_address(raw).ok_or_else(|| format!("无效的 MAC 地址: {raw}"))?
        } else {
            self.peers
                .iter()
                .find(|(fp, _)| fp.eq_ignore_ascii_case(&fp_lower))
                .and_then(|(_, r)| r.wol_mac_addrs.first().copied())
                .or_else(|| {
                    self.known_wol_macs
                        .get(&fp_lower)
                        .and_then(|v| v.first().copied())
                })
                .ok_or_else(|| {
                    "尚未获取到目标设备的网卡 MAC 地址，请先在局域网连接一次".to_owned()
                })?
        };
        let bcast = match broadcast_ipv4.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(
                raw.parse::<Ipv4Addr>()
                    .map_err(|_| format!("无效的广播地址: {raw}"))?
                    .octets(),
            ),
            None => None,
        };
        let target_device_id = self
            .space
            .devices()
            .into_iter()
            .find(|d| d.fingerprint.eq_ignore_ascii_case(&fp_lower))
            .map(|d| DeviceId::new(d.name));
        // Prefer an online same-Personal-Space peer that supports Wake-on-LAN proxy (favoring LAN
        // peers when available; over WAN, any online desktop in the same space can proxy LAN WoL).
        let proxy_peer = self
            .peers
            .iter()
            .filter(|(fp, r)| {
                !fp.eq_ignore_ascii_case(&fp_lower)
                    && self.space.allows(fp)
                    && r.supports_wake_on_lan
            })
            .min_by_key(|(_, r)| u8::from(r.connection_path.is_wan()))
            .map(|(_, r)| r.id.clone());
        let client = self.hub.client();
        self.jobs.spawn(async move {
            let result = client
                .send_wake_on_lan(fp_lower.clone(), target_device_id, mac, bcast, proxy_peer)
                .await;
            Job::WakeOnLan {
                target_fingerprint: fp_lower,
                result,
            }
        });
        Ok(())
    }
}

fn connection_path_code(path: &ConnectionPath) -> &'static str {
    match path {
        ConnectionPath::DirectLan => "lan",
        ConnectionPath::DirectWan => "p2p",
        ConnectionPath::Relay { .. } => "relay",
    }
}

fn build_usp_request(
    mode: Option<&str>,
    max_width: Option<u32>,
    target_fps: Option<u32>,
    display_index: Option<u32>,
    enable_audio: Option<bool>,
) -> (UspStreamRequest, bool) {
    let requested_mode = parse_stream_mode(mode);
    let effective_mode =
        coerce_mobile_stream_mode_for_caps(requested_mode, mobile_has_hw_video_decoder());
    let audio_supported = mobile_audio_playback_supported();
    // Negotiate Opus audio when supported (unless caller explicitly requested `Some(false)`),
    // while keeping initial playback muted by default unless `enable_audio == Some(true)`.
    let effective_audio = audio_supported && enable_audio.unwrap_or(true);
    let initial_audio_muted = !effective_audio || !enable_audio.unwrap_or(false);
    (
        UspStreamRequest {
            request_id: 0,
            mode: effective_mode,
            max_width: max_width.unwrap_or(1920).clamp(640, 3840),
            target_fps: target_fps.unwrap_or(60).clamp(15, 120),
            display_index: display_index.unwrap_or(0).min(15),
            enable_audio: effective_audio,
        },
        initial_audio_muted,
    )
}

async fn admit(
    local: &DeviceInfo,
    space: &PersonalSpace,
    session: PeerSession,
) -> Result<PeerSession> {
    if session.remote_device().id == local.id {
        session.close("duplicate local name");
        return Err("两台设备同名，请先修改设备名".into());
    }
    space.admit(&session, local).await?;
    Ok(session)
}

fn load_peer_addrs(path: &Path) -> HashMap<String, Vec<SocketAddr>> {
    let Ok(bytes) = std::fs::read(path) else {
        return HashMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_peer_addrs(path: &Path, addrs: &HashMap<String, Vec<SocketAddr>>) {
    let Ok(bytes) = serde_json::to_vec(addrs) else {
        return;
    };
    let _ = write_atomic(path, &bytes);
}

fn purge_local_bootstrap_relay_files(
    cfg: &mut WanRelayConfig,
    secret: &mut WanRelaySecret,
    cfg_path: &Path,
    secret_path: &Path,
) {
    let had_bootstrap = cfg.enabled
        || cfg.mode != "custom"
        || !cfg.control_addr.is_empty()
        || !cfg.tls_sha256_pin.is_empty()
        || !cfg.node_name.is_empty()
        || secret.has_token();
    if had_bootstrap {
        cfg.enabled = false;
        "custom".clone_into(&mut cfg.mode);
        cfg.control_addr.clear();
        cfg.tls_sha256_pin.clear();
        cfg.node_name.clear();
        cfg.enable_p2p = true;
        let _ = secret.set_token("");
        if cfg_path.try_exists().unwrap_or(false) {
            let _ = cfg.save_to_path(cfg_path);
        }
    }
    let _ = secret.set_token("");
    if secret_path.try_exists().unwrap_or(false) {
        // Overwrite with empty secret first so a transient unlink failure (e.g. Windows file lock)
        // never leaves an old workspace's bearer token recoverable on disk.
        let _ = secret.save_to_path(secret_path);
        let _ = std::fs::remove_file(secret_path);
    }
}

/// Ephemeral one-shot QUIC OTP pusher reusing an existing live `PersonalSpace` instance so
/// in-memory revocations, blocked states, and roster mutations are never bypassed or overwritten.
#[allow(clippy::too_many_arguments)]
pub async fn push_otp_oneshot_with_space<S: std::hash::BuildHasher>(
    identity: NodeIdentity,
    space: PersonalSpace,
    local: DeviceInfo,
    code: String,
    sender: Option<String>,
    extra_nearby: Vec<(String, SocketAddr)>,
    exclude_fps: HashSet<String, S>,
    overall_timeout: Duration,
) -> Result<OtpDeliveryReport> {
    if code.is_empty() || code.len() > MAX_INLINE_CLIPBOARD_BYTES {
        return Err("验证码长度无效".into());
    }
    if !space.joined() || space.is_blocked() {
        return Ok(OtpDeliveryReport::default());
    }

    let excluded: HashSet<String> = exclude_fps
        .into_iter()
        .map(|fp| fp.to_ascii_lowercase())
        .collect();
    let addr_cache_path = space.path().with_file_name("personal-peer-addrs-v1.json");
    let mut cached = load_peer_addrs(&addr_cache_path);
    let mut cache_dirty = false;

    for (short_code, addr) in extra_nearby {
        if let Some(fp) = space.reconnect_candidate(&short_code)
            && space.allows(&fp)
        {
            let list = cached.entry(fp).or_default();
            if list.first() != Some(&addr) {
                list.retain(|a| *a != addr);
                list.insert(0, addr);
                list.truncate(3);
                cache_dirty = true;
            }
        }
    }
    if cache_dirty {
        save_peer_addrs(&addr_cache_path, &cached);
    }

    let targets: Vec<(String, Vec<SocketAddr>)> = cached
        .into_iter()
        .filter(|(fp, addrs)| {
            space.allows(fp) && !excluded.contains(&fp.to_ascii_lowercase()) && !addrs.is_empty()
        })
        .collect();

    let mut confirmed_fps = Vec::new();
    if !targets.is_empty() {
        let (node, _) = listen(&local, &identity)?;
        let deadline = Instant::now() + overall_timeout;
        let mut tasks = JoinSet::new();
        for (fp, addrs) in targets {
            let node = node.clone();
            let local = local.clone();
            let space = space.clone();
            let code = code.clone();
            let sender = sender.clone();
            tasks.spawn(async move {
                deliver_otp_to_member(node, local, space, fp, addrs, code, sender, deadline).await
            });
        }

        while let Ok(Some(res)) = timeout(
            deadline.saturating_duration_since(Instant::now()),
            tasks.join_next(),
        )
        .await
        {
            if let Ok(Some(fp)) = res {
                confirmed_fps.push(fp.to_ascii_lowercase());
            }
        }
        tasks.abort_all();
        node.close("otp oneshot done");
    }

    let confirmed_set: HashSet<&str> = confirmed_fps.iter().map(String::as_str).collect();
    let remaining_eligible = space
        .devices()
        .into_iter()
        .filter(|m| {
            let fp = m.fingerprint.to_ascii_lowercase();
            !m.paused && !excluded.contains(&fp) && !confirmed_set.contains(fp.as_str())
        })
        .count();
    Ok(OtpDeliveryReport {
        confirmed_fps,
        remaining_eligible,
    })
}

/// Cold-start variant of [`push_otp_oneshot_with_space`] that opens the persisted identity and
/// roster when no live `MobileSpace` engine is running in this process.
pub async fn push_otp_oneshot_detailed<S: std::hash::BuildHasher>(
    identity_path: &Path,
    local: DeviceInfo,
    code: String,
    sender: Option<String>,
    extra_nearby: Vec<(String, SocketAddr)>,
    exclude_fps: HashSet<String, S>,
    overall_timeout: Duration,
) -> Result<OtpDeliveryReport> {
    if code.is_empty() || code.len() > MAX_INLINE_CLIPBOARD_BYTES {
        return Err("验证码长度无效".into());
    }
    let roster_path = identity_path.with_file_name("personal-space-v1.json");
    if !roster_path.try_exists().map_err(|e| e.to_string())? {
        return Ok(OtpDeliveryReport::default());
    }
    let identity = NodeIdentity::load_from_file(identity_path).map_err(|e| e.to_string())?;
    let space = PersonalSpace::open(roster_path, identity.clone())?;
    push_otp_oneshot_with_space(
        identity,
        space,
        local,
        code,
        sender,
        extra_nearby,
        exclude_fps,
        overall_timeout,
    )
    .await
}

/// Ephemeral one-shot QUIC OTP pusher used when a mobile app wakes briefly in the background
/// (such as an iOS 17+ Shortcuts `AppIntent` automation) and has no live long-lived connections.
///
/// Reuses the device's existing signed `PersonalSpace` identity and mTLS admission; never creates
/// a new identity, never sends to non-personal or paused devices, and never queues offline OTPs.
pub async fn push_otp_oneshot(
    identity_path: &Path,
    local: DeviceInfo,
    code: String,
    sender: Option<String>,
    extra_nearby: Vec<(String, SocketAddr)>,
    overall_timeout: Duration,
) -> Result<usize> {
    Ok(push_otp_oneshot_detailed(
        identity_path,
        local,
        code,
        sender,
        extra_nearby,
        HashSet::new(),
        overall_timeout,
    )
    .await?
    .confirmed_fps
    .len())
}

#[allow(clippy::too_many_arguments)]
async fn deliver_otp_to_member(
    node: QuicNode,
    local: DeviceInfo,
    space: PersonalSpace,
    expected_fp: String,
    addrs: Vec<SocketAddr>,
    code: String,
    sender: Option<String>,
    deadline: Instant,
) -> Option<String> {
    for addr in addrs.into_iter().take(3) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_millis(200) {
            return None;
        }
        let dial_budget = remaining.min(Duration::from_secs(2));
        let Ok(Ok(session)) = timeout(
            dial_budget,
            node.connect_personal(addr, PersonalLink::Resume),
        )
        .await
        else {
            continue;
        };
        if !session
            .remote_fingerprint()
            .full_hex()
            .eq_ignore_ascii_case(&expected_fp)
            || session.personal_link() != Some(PersonalLink::Resume)
        {
            session.close("identity mismatch");
            continue;
        }
        let Ok(Ok(session)) = timeout(
            deadline.saturating_duration_since(Instant::now()),
            admit(&local, &space, session),
        )
        .await
        else {
            continue;
        };
        let delivered =
            send_otp_on_session(&session, &local, &code, sender.as_deref(), deadline).await;
        session.close("otp oneshot done");
        return delivered.then_some(expected_fp);
    }
    None
}

async fn send_otp_on_session(
    session: &PeerSession,
    local: &DeviceInfo,
    code: &str,
    sender: Option<&str>,
    deadline: Instant,
) -> bool {
    let supports_inline = negotiate_inline_clipboard(session, deadline).await;
    let generation = now_ms().max(1);
    let offer_id = PayloadId(generation);
    if supports_inline {
        send_otp_inline(session, local, offer_id, generation, code, sender, deadline).await
    } else {
        send_otp_legacy(session, local, offer_id, generation, code, deadline).await
    }
}

async fn negotiate_inline_clipboard(session: &PeerSession, deadline: Instant) -> bool {
    let _ = session
        .send_control(&ControlMessage::TableSyncRequest {
            circle_id: CLIPBOARD_INLINE_CAP_PROBE.to_owned(),
        })
        .await;

    let probe_deadline = (Instant::now() + Duration::from_millis(800)).min(deadline);
    while Instant::now() < probe_deadline {
        let rem = probe_deadline.saturating_duration_since(Instant::now());
        match timeout(rem, session.recv_control()).await {
            Ok(Ok(Some(ControlMessage::TableSyncRequest { circle_id })))
                if circle_id == CLIPBOARD_INLINE_CAP_PROBE =>
            {
                return true;
            }
            Ok(Ok(Some(ControlMessage::Heartbeat { sent_at_ms }))) => {
                let _ = session
                    .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                    .await;
            }
            Ok(Ok(Some(_))) => {}
            _ => break,
        }
    }
    false
}

async fn send_otp_inline(
    session: &PeerSession,
    local: &DeviceInfo,
    offer_id: PayloadId,
    generation: u64,
    code: &str,
    sender: Option<&str>,
    deadline: Instant,
) -> bool {
    let inline = InlineClipboard {
        id: offer_id,
        source: local.id.clone(),
        generation,
        text: code.to_owned(),
        sensitive: true,
        label: sender
            .map(|s| s.trim().chars().take(48).collect::<String>())
            .filter(|s| !s.is_empty()),
    };
    if session
        .send_control(&ControlMessage::ClipboardInline(Box::new(inline)))
        .await
        .is_err()
    {
        return false;
    }
    // Wait for explicit application-level inline clipboard ACK correlated to `offer_id`
    // so stale-generation rejections or dropped streams cannot falsely confirm delivery.
    let expected_accept = format!("{CLIPBOARD_INLINE_ACK_PREFIX}{}:1", offer_id.0);
    let expected_reject = format!("{CLIPBOARD_INLINE_ACK_PREFIX}{}:0", offer_id.0);
    let ack_deadline = (Instant::now() + Duration::from_millis(1500)).min(deadline);
    while Instant::now() < ack_deadline {
        let rem = ack_deadline.saturating_duration_since(Instant::now());
        match timeout(rem, session.recv_control()).await {
            Ok(Ok(Some(ControlMessage::TableSyncRequest { circle_id })))
                if circle_id == expected_accept =>
            {
                return true;
            }
            Ok(Ok(Some(ControlMessage::TableSyncRequest { circle_id })))
                if circle_id == expected_reject =>
            {
                return false;
            }
            Ok(Ok(Some(ControlMessage::Heartbeat { sent_at_ms }))) => {
                let _ = session
                    .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                    .await;
            }
            Ok(Ok(Some(_))) => {}
            _ => return false,
        }
    }
    false
}

async fn send_otp_legacy(
    session: &PeerSession,
    local: &DeviceInfo,
    offer_id: PayloadId,
    generation: u64,
    code: &str,
    deadline: Instant,
) -> bool {
    let offer = PayloadOffer {
        id: offer_id,
        source: local.id.clone(),
        generation,
        kind: PayloadKind::Clipboard {
            mime_types: vec!["text/plain".to_owned()],
        },
        total_bytes: code.len() as u64,
        lazy: true,
    };
    if session
        .send_control(&ControlMessage::ClipboardOffer(offer))
        .await
        .is_err()
    {
        return false;
    }
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match timeout(rem, session.recv_control()).await {
            Ok(Ok(Some(ControlMessage::ClipboardFetchRequest {
                offer_id: req_id,
                mime_type,
            }))) if req_id == offer_id && mime_type == "text/plain" => {
                let send_rem = deadline.saturating_duration_since(Instant::now());
                if send_rem.is_zero() {
                    return false;
                }
                return matches!(
                    timeout(
                        send_rem,
                        session.send_clipboard_bulk_confirmed(req_id, mime_type, code.as_bytes()),
                    )
                    .await,
                    Ok(Ok(_))
                );
            }
            Ok(Ok(Some(ControlMessage::Heartbeat { sent_at_ms }))) => {
                let _ = session
                    .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                    .await;
            }
            Ok(Ok(Some(_))) => {}
            _ => break,
        }
    }
    false
}

static NEXT_ONESHOT_CLIP_NONCE: AtomicU64 = AtomicU64::new(1);

const fn is_desktop_platform(platform: Platform) -> bool {
    !matches!(platform, Platform::Ios | Platform::Android)
}

fn format_short_code_from_hex(fp_hex: &str) -> String {
    let up = fp_hex.trim().to_ascii_uppercase();
    if up.len() < 12 {
        return up;
    }
    format!("{}-{}-{}", &up[0..4], &up[4..8], &up[8..12])
}

fn member_matches_target_query(fp_lower: &str, name: &str, query: &str) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    let code = format_short_code_from_hex(fp_lower).to_ascii_lowercase();
    fp_lower == q || fp_lower.starts_with(&q) || code == q || name.to_ascii_lowercase().contains(&q)
}

fn select_eligible_clipboard_member_fps(
    space: &PersonalSpace,
    target_query: Option<&str>,
) -> HashSet<String> {
    let desktops: Vec<_> = space
        .devices()
        .into_iter()
        .filter(|m| !m.paused && is_desktop_platform(m.platform))
        .collect();
    let query = target_query.map(str::trim).filter(|s| !s.is_empty());
    if let Some(q) = query {
        return desktops
            .into_iter()
            .filter_map(|m| {
                let fp = m.fingerprint.to_ascii_lowercase();
                member_matches_target_query(&fp, &m.name, q).then_some(fp)
            })
            .collect();
    }
    desktops
        .into_iter()
        .map(|m| m.fingerprint.to_ascii_lowercase())
        .collect()
}

struct OneshotClipboardLease {
    acquired: HashSet<String>,
    busy_or_live: HashSet<String>,
    lease_id: u64,
    tx: mpsc::UnboundedSender<ActorCmd>,
}

impl Drop for OneshotClipboardLease {
    fn drop(&mut self) {
        let _ = self.tx.send(ActorCmd::ReleaseOneshotClipboardLease {
            lease_id: self.lease_id,
        });
    }
}

fn rank_clipboard_freshness(
    copied_at_ms: Option<i64>,
    is_unchanged: bool,
    mime_type: &str,
    fp: &str,
) -> ClipboardFreshnessRank {
    // Lower tuple = fresher / higher priority.
    // Normalizing every candidate's `age_ms` to a shared monotonic timeline (`copied_at_ms`)
    // guarantees accurate comparison across sequential passes (live -> oneshot -> Bonjour).
    // Both `Fetched` and `Unchanged` compete on the same freshness scale so an older desktop can
    // never overwrite a fresher desktop that returned `Unchanged` on a repeated pull.
    (
        u8::from(copied_at_ms.is_none()),
        std::cmp::Reverse(copied_at_ms.unwrap_or(i64::MIN)),
        u8::from(!is_unchanged),
        u8::from(!clipboard_pull::is_image_mime(mime_type)),
        fp.to_owned(),
    )
}

fn content_rank_of_status(status: &DesktopClipboardFetchStatus) -> Option<ClipboardFreshnessRank> {
    match status {
        DesktopClipboardFetchStatus::Fetched {
            mime_type,
            source_fp,
            copied_at_ms,
            ..
        } => Some(rank_clipboard_freshness(
            *copied_at_ms,
            false,
            mime_type,
            source_fp,
        )),
        DesktopClipboardFetchStatus::Unchanged {
            mime_type,
            source_fp,
            copied_at_ms,
            ..
        } => Some(rank_clipboard_freshness(
            *copied_at_ms,
            true,
            mime_type,
            source_fp,
        )),
        _ => None,
    }
}

const fn non_content_status_priority(status: &DesktopClipboardFetchStatus) -> u8 {
    match status {
        DesktopClipboardFetchStatus::TooLarge { .. } => 4,
        DesktopClipboardFetchStatus::Denied { .. } => 3,
        DesktopClipboardFetchStatus::Empty => 2,
        DesktopClipboardFetchStatus::Offline => 1,
        DesktopClipboardFetchStatus::Blocked => 0,
        DesktopClipboardFetchStatus::Fetched { .. }
        | DesktopClipboardFetchStatus::Unchanged { .. } => 5,
    }
}

/// Selects the fresher / higher-priority status between two desktop clipboard fetch results using
/// the same unified monotonic freshness ordering across `Fetched` and `Unchanged`.
/// `Blocked` is terminal and always takes precedence over earlier content.
#[must_use]
pub fn pick_preferred_clipboard_status(
    first: DesktopClipboardFetchStatus,
    second: DesktopClipboardFetchStatus,
) -> DesktopClipboardFetchStatus {
    if matches!(first, DesktopClipboardFetchStatus::Blocked)
        || matches!(second, DesktopClipboardFetchStatus::Blocked)
    {
        return DesktopClipboardFetchStatus::Blocked;
    }
    match (
        content_rank_of_status(&first),
        content_rank_of_status(&second),
    ) {
        (Some(r1), Some(r2)) => {
            if r2 < r1 {
                second
            } else {
                first
            }
        }
        (Some(_), None) => first,
        (None, Some(_)) => second,
        (None, None) => {
            if non_content_status_priority(&second) > non_content_status_priority(&first) {
                second
            } else {
                first
            }
        }
    }
}

/// Merges two `DesktopClipboardFetchReport`s (for example live-connection + one-shot fallback)
/// using the unified monotonic freshness comparator.
#[must_use]
pub fn merge_desktop_clipboard_reports(
    first: DesktopClipboardFetchReport,
    second: DesktopClipboardFetchReport,
) -> DesktopClipboardFetchReport {
    let status = pick_preferred_clipboard_status(first.status, second.status);
    if matches!(status, DesktopClipboardFetchStatus::Blocked) {
        return DesktopClipboardFetchReport {
            status: DesktopClipboardFetchStatus::Blocked,
            responded_fps: Vec::new(),
            live_fps: Vec::new(),
            remaining_eligible: 0,
        };
    }

    let mut responded_fps = first.responded_fps;
    responded_fps.extend(second.responded_fps);
    responded_fps.sort();
    responded_fps.dedup();

    let mut live_fps = first.live_fps;
    live_fps.extend(second.live_fps);
    live_fps.sort();
    live_fps.dedup();

    DesktopClipboardFetchReport {
        status,
        responded_fps,
        live_fps,
        remaining_eligible: second.remaining_eligible,
    }
}

fn build_clipboard_fetch_report<S: std::hash::BuildHasher>(
    eligible_fps: &HashSet<String>,
    excluded_fps: &HashSet<String, S>,
    responded: Vec<(String, String, ClipboardPullResult, i64)>,
) -> DesktopClipboardFetchReport {
    let mut responded_fps: Vec<String> = responded.iter().map(|(fp, ..)| fp.clone()).collect();
    responded_fps.sort();
    responded_fps.dedup();
    let responded_set: HashSet<&str> = responded_fps.iter().map(String::as_str).collect();
    let remaining_eligible = eligible_fps
        .iter()
        .filter(|fp| !excluded_fps.contains(fp.as_str()) && !responded_set.contains(fp.as_str()))
        .count();

    let mut best_status = DesktopClipboardFetchStatus::Offline;
    for (fp, name, outcome, observed_now_ms) in responded {
        let candidate = match outcome {
            ClipboardPullResult::Fetched {
                mime_type,
                bytes,
                digest,
                age_ms,
            } => DesktopClipboardFetchStatus::Fetched {
                mime_type,
                bytes,
                digest,
                source_fp: fp,
                source_name: name,
                age_ms,
                copied_at_ms: normalize_copied_at_ms(age_ms, observed_now_ms),
            },
            ClipboardPullResult::Unchanged {
                mime_type,
                digest,
                byte_len,
                age_ms,
            } => DesktopClipboardFetchStatus::Unchanged {
                mime_type,
                digest,
                byte_len,
                source_fp: fp,
                source_name: name,
                age_ms,
                copied_at_ms: normalize_copied_at_ms(age_ms, observed_now_ms),
            },
            ClipboardPullResult::TooLarge { byte_len } => DesktopClipboardFetchStatus::TooLarge {
                byte_len,
                source_fp: fp,
                source_name: name,
            },
            ClipboardPullResult::Denied => DesktopClipboardFetchStatus::Denied {
                source_fp: fp,
                source_name: name,
            },
            ClipboardPullResult::Empty => DesktopClipboardFetchStatus::Empty,
        };
        best_status = pick_preferred_clipboard_status(best_status, candidate);
    }

    DesktopClipboardFetchReport {
        status: best_status,
        responded_fps,
        live_fps: Vec::new(),
        remaining_eligible,
    }
}

/// Ephemeral one-shot QUIC clipboard puller reusing an existing live `PersonalSpace` instance so
/// revocations, paused peers, and blocked states are strictly enforced.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_desktop_clipboard_oneshot_with_space<
    H: std::hash::BuildHasher,
    S: std::hash::BuildHasher,
>(
    identity: NodeIdentity,
    space: PersonalSpace,
    local: DeviceInfo,
    prefer: ClipboardPullPreference,
    known_digests: HashMap<String, String, H>,
    target_query: Option<String>,
    max_bytes: u64,
    extra_nearby: Vec<(String, SocketAddr)>,
    exclude_fps: HashSet<String, S>,
    overall_timeout: Duration,
) -> Result<DesktopClipboardFetchReport> {
    fetch_desktop_clipboard_oneshot_with_live_guard(
        identity,
        space,
        local,
        prefer,
        known_digests,
        target_query,
        max_bytes,
        extra_nearby,
        exclude_fps,
        None,
        overall_timeout,
    )
    .await
}

/// Same as [`fetch_desktop_clipboard_oneshot_with_space`], additionally acquiring an actor-owned
/// per-fingerprint reservation on `live_guard` covering admission and cleanup (failing closed if
/// ownership cannot be established) so healthy live sessions are never replaced or disconnected.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn fetch_desktop_clipboard_oneshot_with_live_guard<
    H: std::hash::BuildHasher,
    S: std::hash::BuildHasher,
>(
    identity: NodeIdentity,
    space: PersonalSpace,
    local: DeviceInfo,
    prefer: ClipboardPullPreference,
    known_digests: HashMap<String, String, H>,
    target_query: Option<String>,
    max_bytes: u64,
    extra_nearby: Vec<(String, SocketAddr)>,
    exclude_fps: HashSet<String, S>,
    live_guard: Option<MobileSpace>,
    overall_timeout: Duration,
) -> Result<DesktopClipboardFetchReport> {
    if !space.joined() || space.is_blocked() {
        return Ok(DesktopClipboardFetchReport {
            status: DesktopClipboardFetchStatus::Blocked,
            responded_fps: Vec::new(),
            live_fps: Vec::new(),
            remaining_eligible: 0,
        });
    }

    let eligible_fps = select_eligible_clipboard_member_fps(&space, target_query.as_deref());
    let mut excluded: HashSet<String> = exclude_fps
        .into_iter()
        .map(|fp| fp.to_ascii_lowercase())
        .collect();
    if eligible_fps.is_empty() {
        return Ok(DesktopClipboardFetchReport {
            status: DesktopClipboardFetchStatus::Offline,
            responded_fps: Vec::new(),
            live_fps: Vec::new(),
            remaining_eligible: 0,
        });
    }

    let mut live_fps: Vec<String> = Vec::new();
    let candidate_fps: Vec<String> = eligible_fps
        .iter()
        .filter(|fp| !excluded.contains(fp.as_str()) && space.allows(fp))
        .cloned()
        .collect();

    // Hold actor-owned per-fingerprint reservation across dialing, admission, transfer, and close.
    // Fail closed if the actor is busy or stopped so we never race with an active live session.
    let lease_guard: Option<OneshotClipboardLease> = if let Some(ref live) = live_guard {
        if candidate_fps.is_empty() {
            None
        } else if let Ok(lease) = live
            .acquire_oneshot_clipboard_lease(candidate_fps.clone())
            .await
        {
            for fp in &lease.busy_or_live {
                live_fps.push(fp.clone());
                excluded.insert(fp.clone());
            }
            live_fps.sort();
            live_fps.dedup();
            Some(lease)
        } else {
            // Ownership could not be established -> fail closed and dial zero peers.
            for fp in candidate_fps {
                live_fps.push(fp.clone());
                excluded.insert(fp);
            }
            live_fps.sort();
            live_fps.dedup();
            let mut report = build_clipboard_fetch_report(&eligible_fps, &excluded, Vec::new());
            report.live_fps = live_fps;
            return Ok(report);
        }
    } else {
        None
    };

    let addr_cache_path = space.path().with_file_name("personal-peer-addrs-v1.json");
    let mut cached = load_peer_addrs(&addr_cache_path);
    let mut cache_dirty = false;
    for (short_code, addr) in extra_nearby {
        if let Some(fp) = space.reconnect_candidate(&short_code)
            && space.allows(&fp)
        {
            let list = cached.entry(fp).or_default();
            if list.first() != Some(&addr) {
                list.retain(|a| *a != addr);
                list.insert(0, addr);
                list.truncate(3);
                cache_dirty = true;
            }
        }
    }
    if cache_dirty {
        save_peer_addrs(&addr_cache_path, &cached);
    }

    let member_meta: HashMap<String, (String, Platform)> = space
        .devices()
        .into_iter()
        .map(|m| (m.fingerprint.to_ascii_lowercase(), (m.name, m.platform)))
        .collect();

    let targets: Vec<(String, String, Vec<SocketAddr>)> = cached
        .into_iter()
        .filter_map(|(fp, addrs)| {
            let fp_lower = fp.to_ascii_lowercase();
            let leased = lease_guard
                .as_ref()
                .is_none_or(|l| l.acquired.contains(&fp_lower));
            if !leased
                || !eligible_fps.contains(&fp_lower)
                || !space.allows(&fp_lower)
                || excluded.contains(&fp_lower)
                || addrs.is_empty()
            {
                return None;
            }
            let (name, platform) = member_meta
                .get(&fp_lower)
                .cloned()
                .unwrap_or_else(|| (fp_lower.clone(), Platform::Linux));
            if !is_desktop_platform(platform) {
                return None;
            }
            Some((fp_lower, name, addrs))
        })
        .collect();

    let cap = if max_bytes == 0 {
        DEFAULT_CLIPBOARD_PULL_BYTES
    } else {
        max_bytes.clamp(1, MAX_CLIPBOARD_PULL_BYTES)
    };

    let mut responded = Vec::new();
    if !targets.is_empty() {
        let (node, _) = listen(&local, &identity)?;
        let deadline = Instant::now() + overall_timeout;
        let mut tasks = JoinSet::new();
        for (fp, name, addrs) in targets {
            let node = node.clone();
            let local = local.clone();
            let space = space.clone();
            let known = known_digests.get(&fp).cloned();
            tasks.spawn(async move {
                let res = pull_clipboard_from_member(
                    node, local, space, &fp, addrs, prefer, known, cap, deadline,
                )
                .await;
                res.map(|outcome| (fp, name, outcome, clipboard_monotonic_now_ms()))
            });
        }

        while let Ok(Some(joined)) = timeout(
            deadline.saturating_duration_since(Instant::now()),
            tasks.join_next(),
        )
        .await
        {
            if let Ok(Some(item)) = joined {
                responded.push(item);
            }
        }
        tasks.abort_all();
        node.close("clipboard pull oneshot done");
    }

    // Revalidate PersonalSpace status before returning content (e.g. if user left Personal Space
    // or revoked a desktop while QUIC transfers were in flight).
    if !space.joined() || space.is_blocked() {
        return Ok(DesktopClipboardFetchReport {
            status: DesktopClipboardFetchStatus::Blocked,
            responded_fps: Vec::new(),
            live_fps: Vec::new(),
            remaining_eligible: 0,
        });
    }
    responded.retain(|(fp, ..)| space.allows(fp));

    let mut report = build_clipboard_fetch_report(&eligible_fps, &excluded, responded);
    report.live_fps = live_fps;
    Ok(report)
}

/// Cold-start variant of [`fetch_desktop_clipboard_oneshot_with_space`] opening the persisted
/// identity and signed roster when no live `MobileSpace` engine is running in this process.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_desktop_clipboard_oneshot_detailed<
    H: std::hash::BuildHasher,
    S: std::hash::BuildHasher,
>(
    identity_path: &Path,
    local: DeviceInfo,
    prefer: ClipboardPullPreference,
    known_digests: HashMap<String, String, H>,
    target_query: Option<String>,
    max_bytes: u64,
    extra_nearby: Vec<(String, SocketAddr)>,
    exclude_fps: HashSet<String, S>,
    overall_timeout: Duration,
) -> Result<DesktopClipboardFetchReport> {
    let roster_path = identity_path.with_file_name("personal-space-v1.json");
    if !roster_path.try_exists().map_err(|e| e.to_string())? {
        return Ok(DesktopClipboardFetchReport {
            status: DesktopClipboardFetchStatus::Blocked,
            responded_fps: Vec::new(),
            live_fps: Vec::new(),
            remaining_eligible: 0,
        });
    }
    let identity = NodeIdentity::load_from_file(identity_path).map_err(|e| e.to_string())?;
    let space = PersonalSpace::open(roster_path, identity.clone())?;
    fetch_desktop_clipboard_oneshot_with_space(
        identity,
        space,
        local,
        prefer,
        known_digests,
        target_query,
        max_bytes,
        extra_nearby,
        exclude_fps,
        overall_timeout,
    )
    .await
}

struct AbortTasksOnDrop<T> {
    handles: Vec<tokio::task::JoinHandle<T>>,
}

impl<T> Drop for AbortTasksOnDrop<T> {
    fn drop(&mut self) {
        for h in &self.handles {
            h.abort();
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn pull_clipboard_from_member(
    node: QuicNode,
    local: DeviceInfo,
    space: PersonalSpace,
    expected_fp: &str,
    addrs: Vec<SocketAddr>,
    prefer: ClipboardPullPreference,
    known_digest: Option<String>,
    max_bytes: u64,
    deadline: Instant,
) -> Option<ClipboardPullResult> {
    for addr in addrs.into_iter().take(3) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_millis(200) {
            return None;
        }
        let dial_budget = remaining.min(Duration::from_secs(2));
        let Ok(Ok(session)) = timeout(
            dial_budget,
            node.connect_personal(addr, PersonalLink::Resume),
        )
        .await
        else {
            continue;
        };
        if !session
            .remote_fingerprint()
            .full_hex()
            .eq_ignore_ascii_case(expected_fp)
            || session.personal_link() != Some(PersonalLink::Resume)
        {
            session.close("identity mismatch");
            continue;
        }
        let Ok(Ok(session)) = timeout(
            deadline.saturating_duration_since(Instant::now()),
            admit(&local, &space, session),
        )
        .await
        else {
            continue;
        };
        let result =
            pull_clipboard_on_session(&session, prefer, known_digest.clone(), max_bytes, deadline)
                .await;
        session.close("clipboard pull oneshot done");
        return result;
    }
    None
}

#[allow(clippy::too_many_lines)]
async fn pull_clipboard_on_session(
    session: &PeerSession,
    prefer: ClipboardPullPreference,
    known_digest: Option<String>,
    max_bytes: u64,
    deadline: Instant,
) -> Option<ClipboardPullResult> {
    let seq = NEXT_ONESHOT_CLIP_NONCE.fetch_add(1, Ordering::Relaxed);
    let nonce = (now_ms().wrapping_shl(12) ^ seq) & 0x0000_ffff_ffff_ffff;
    let nonce = nonce.max(1);
    let expected_offer_id = clipboard_pull::pull_payload_id(nonce);
    let cap = max_bytes.clamp(1, MAX_CLIPBOARD_PULL_BYTES);
    let req = ClipboardPullRequest {
        nonce,
        prefer,
        known_digest,
        max_bytes: cap,
    };
    if session
        .send_control(&ControlMessage::TableSyncRequest {
            circle_id: req.encode(),
        })
        .await
        .is_err()
    {
        return None;
    }

    // Run control-frame reception and clipboard-only bulk reception in independent tasks so
    // `tokio::select!` never cancels a partially-read control frame or multi-MB PNG stream when
    // heartbeats or headers arrive concurrently.
    let (header_tx, mut header_rx) = oneshot::channel::<ClipboardPullHeader>();
    let (bulk_tx, mut bulk_rx) = oneshot::channel::<std::result::Result<(String, Vec<u8>), u64>>();

    let ctrl_session = session.clone();
    let ctrl_task = tokio::spawn(async move {
        while let Ok(Some(msg)) = ctrl_session.recv_control().await {
            match msg {
                ControlMessage::TableSyncRequest { circle_id } => {
                    if let Some(header) = ClipboardPullHeader::parse(&circle_id)
                        && header.nonce() == nonce
                    {
                        let _ = header_tx.send(header);
                        break;
                    }
                }
                ControlMessage::Heartbeat { sent_at_ms } => {
                    let _ = ctrl_session
                        .send_control(&ControlMessage::HeartbeatAck { sent_at_ms })
                        .await;
                }
                _ => {}
            }
        }
    });

    let bulk_session = session.clone();
    let bulk_task = tokio::spawn(async move {
        loop {
            match bulk_session
                .accept_clipboard_bulk_matching(expected_offer_id, cap)
                .await
            {
                Ok(unbezel_transport::ClipboardBulkMatch::Matched { mime_type, bytes }) => {
                    let _ = bulk_tx.send(Ok((mime_type, bytes)));
                    break;
                }
                Ok(unbezel_transport::ClipboardBulkMatch::TooLarge { byte_len }) => {
                    let _ = bulk_tx.send(Err(byte_len));
                    break;
                }
                Ok(unbezel_transport::ClipboardBulkMatch::Ignored) => {}
                Err(_) => break,
            }
        }
    });

    let _abort_guard = AbortTasksOnDrop {
        handles: vec![ctrl_task, bulk_task],
    };

    let mut pending_header: Option<(String, String, u64, Option<u64>)> = None;
    let mut pending_bulk: Option<(String, Vec<u8>)> = None;
    let mut header_done = false;
    let mut bulk_done = false;
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);

    while !(pending_header.is_some() && pending_bulk.is_some()) {
        if header_done && pending_header.is_none() {
            return None;
        }
        if bulk_done && pending_bulk.is_none() && pending_header.is_some() {
            return None;
        }
        tokio::select! {
            () = &mut sleep => return None,
            res = &mut header_rx, if !header_done => {
                header_done = true;
                let Ok(header) = res else {
                    return None;
                };
                match header {
                    ClipboardPullHeader::Empty { .. } => {
                        return Some(ClipboardPullResult::Empty);
                    }
                    ClipboardPullHeader::TooLarge { byte_len, .. } => {
                        return Some(ClipboardPullResult::TooLarge { byte_len });
                    }
                    ClipboardPullHeader::Denied { .. } => {
                        return Some(ClipboardPullResult::Denied);
                    }
                    ClipboardPullHeader::Unchanged {
                        digest,
                        mime_type,
                        byte_len,
                        age_ms,
                        ..
                    } => {
                        return Some(ClipboardPullResult::Unchanged {
                            mime_type,
                            digest,
                            byte_len,
                            age_ms,
                        });
                    }
                    ClipboardPullHeader::Ok {
                        digest,
                        mime_type,
                        byte_len,
                        age_ms,
                        ..
                    } => {
                        if byte_len > cap {
                            return Some(ClipboardPullResult::TooLarge { byte_len });
                        }
                        pending_header = Some((digest, mime_type, byte_len, age_ms));
                    }
                }
            }
            res = &mut bulk_rx, if !bulk_done => {
                bulk_done = true;
                match res {
                    Ok(Ok((mime_type, bytes))) => {
                        if (bytes.len() as u64) > cap {
                            return Some(ClipboardPullResult::TooLarge {
                                byte_len: bytes.len() as u64,
                            });
                        }
                        pending_bulk = Some((mime_type, bytes));
                    }
                    Ok(Err(byte_len)) => {
                        return Some(ClipboardPullResult::TooLarge { byte_len });
                    }
                    Err(_) => {}
                }
            }
        }
    }

    let (digest, mime_type, byte_len, age_ms) = pending_header?;
    let (bulk_mime, bytes) = pending_bulk?;
    if (bytes.len() as u64) != byte_len || bulk_mime != mime_type {
        return None;
    }
    let actual = clipboard_pull::compute_clipboard_digest(&mime_type, &bytes);
    if actual != digest {
        return None;
    }
    Some(ClipboardPullResult::Fetched {
        mime_type,
        bytes,
        digest,
        age_ms,
    })
}

#[cfg(test)]
mod tests;
