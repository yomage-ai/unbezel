//! Lightweight fixed-capacity in-process flight recorder and counters for `DeskHubRuntime`.
//!
//! Bounded memory (`DEFAULT_FLIGHT_RING_CAPACITY` = 256 events) with zero-allocation hot-path
//! counters for datagram tx/rx, input coalescing, stale warps, slow-peer evictions, glare
//! tie-breaks, modifier healings, display hot-plugs, bulk transfers, and per-peer RTT statistics.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use unbezel_core::{LockRank, OrderedMutex};
use unbezel_platform::{CaptureDiagnostics, InjectorDiagnostics, WindowsElevatedInputStatus};
use unbezel_proto::{APP_VERSION, DisplaySpec};

/// Default bounded event ring buffer size for [`FlightRecorder`].
pub const DEFAULT_FLIGHT_RING_CAPACITY: usize = 256;
/// Maximum 1-second rolling USP telemetry samples retained per stream (60 seconds).
pub const USP_HISTORY_RING_CAPACITY: usize = 60;
/// Maximum concurrent/recent USP stream records retained in [`UspDiagnosticsRegistry`].
pub const MAX_USP_STREAM_DIAG_ENTRIES: usize = 8;
/// Maximum high-frequency media/event trace samples retained in the always-on rolling ring
/// (~68 seconds at 60 fps, or tens of minutes on mostly static desktops).
pub const MAX_TRACE_SAMPLES: usize = 4_096;
/// Separate bounded ring capacity for pointer/button input samples so 1000 Hz mice never evict
/// video/stream frame waterfalls.
pub const MAX_INPUT_TRACE_SAMPLES: usize = 1_024;
/// Maximum number of frozen anomaly / manually marked black-box snapshots retained in memory.
pub const MAX_TRACE_ANOMALY_SNAPSHOTS: usize = 4;
/// Pre-trigger context captured into each frozen anomaly snapshot (20 seconds).
pub const ANOMALY_PRE_WINDOW_MS: u64 = 20_000;
/// Post-trigger recovery tail captured before finalizing an anomaly snapshot (5 seconds).
pub const ANOMALY_POST_WINDOW_MS: u64 = 5_000;
/// Minimum cooldown between automatic anomaly freezes (30 seconds); manual marks bypass this.
pub const ANOMALY_COOLDOWN_MS: u64 = 30_000;
/// Pointer inter-event gap threshold (15 ms) recorded in always-on mode when manual high-density
/// capture is inactive (smooth 125–1000 Hz mouse motion incurs zero lock/alloc overhead).
pub const ALWAYS_ON_INPUT_GAP_US: u64 = 15_000;

/// Category of a structured event recorded in [`FlightRecorder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlightEventKind {
    PeerConnected,
    PeerDisconnected,
    GlareResolved,
    SlowPeerEvicted,
    ModifierHealed,
    DisplayUpdated,
    StaleWarpDropped,
    FocusChanged,
    BulkCompleted,
    BulkError,
    DeadMansSwitch,
    PerfSummary,
    UipiBlocked,
    UspStream,
    Warning,
    StallDetected,
    EdgeApproach,
}

/// Single timestamped entry stored in the bounded [`FlightRecorder`] ring buffer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlightEvent {
    pub seq: u64,
    pub ts_ms: u64,
    pub kind: FlightEventKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
    pub detail: String,
}

/// Monotonic runtime telemetry counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TelemetryCounters {
    pub datagrams_tx: u64,
    pub datagrams_tx_errors: u64,
    pub datagrams_rx: u64,
    pub pointer_tx_frames: u64,
    pub pointer_rx_frames: u64,
    pub pointer_rx_coalesced_batches: u64,
    pub pointer_rx_coalesced_events: u64,
    pub pointer_rx_max_gap_ms: u64,
    pub coalesced_input_batches: u64,
    pub coalesced_input_events: u64,
    pub stale_warps_dropped: u64,
    pub slow_peer_evictions: u64,
    pub glare_tie_breaks_resolved: u64,
    pub modifier_healings: u64,
    pub display_updates: u64,
    pub bulk_bytes_rx: u64,
    pub bulk_bytes_tx: u64,
    pub bulk_errors: u64,
    pub ui_stall_events: u64,
    pub ui_max_stall_ms: u64,
    pub hook_stall_events: u64,
    pub hook_max_stall_ms: u64,
    pub edge_approach_starts: u64,
    pub edge_approach_resets: u64,
    pub edge_glow_reopens: u64,
}

/// Per-peer QUIC RTT summary included in [`DiagnosticsSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerRttStats {
    pub peer_id: String,
    pub remote_addr: String,
    pub is_outbound: bool,
    pub rtt_ms: f64,
    pub min_rtt_ms: f64,
    pub max_rtt_ms: f64,
    pub samples: u64,
}

/// One 1-second rolling telemetry bucket for an active USP sender or receiver stream.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UspSecondSample {
    pub ts_ms: u64,
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub rtt_us: u64,
    pub rtt_p99_us: u64,
    pub loss_pct: f32,
    pub fec_recovered: u64,
    pub frames_dropped: u64,
    /// Hardware video decode duration in microseconds (receiver role).
    pub decode_us: u64,
    /// Frame RGBA/Metal prep duration in microseconds (receiver role).
    pub frame_prep_us: u64,
    /// Inter-frame arrival or emit interval in microseconds.
    pub frame_interval_us: u64,
    /// External encoder read wait / encode time in microseconds (sender role).
    pub encode_wait_us: u64,
    /// Packetize + encrypt + UDP/QUIC send duration in microseconds (sender role).
    pub send_us: u64,
    pub keyframes: u64,
}

/// Cold-start / slide-in startup timing breakdown (in milliseconds) for diagnosing slow stream
/// startup (e.g. pushing mouse to Phone Drawer edge -> first live frame visible).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UspStartupTiming {
    /// Receiver: `StreamOffer` sent -> `StreamAccept` received (QUIC RTT + remote encoder setup).
    pub offer_to_accept_ms: u64,
    /// Receiver: local hardware decoder + audio sink acquisition/setup duration (ms).
    pub receiver_decoder_setup_ms: u64,
    /// Receiver: `StreamAccept` received -> first decoded visual frame ready.
    pub accept_to_first_frame_ms: u64,
    /// Receiver: total `StreamOffer` sent -> first decoded visual frame ready.
    pub offer_to_first_frame_ms: u64,
    /// Sender: `StreamOffer` received -> external/HW encoder + mirror display ready (`MediaCodec` / `VirtualDisplay`).
    pub sender_encoder_setup_ms: u64,
    /// Sender: `StreamOffer` received -> `StreamAccept` sent on control stream.
    pub sender_offer_to_accept_ms: u64,
    /// Sender: encoder started -> very first video frame emitted to USP transport.
    pub sender_first_frame_ms: u64,
    /// Daemon-reported breakdown inside Android `UnbezelShellDaemon` (ms): `MediaCodec` configure/start + `VirtualDisplay`.
    pub daemon_codec_setup_ms: u64,
    pub daemon_mirror_setup_ms: u64,
}

/// Live & recently-ended USP stream diagnostics surfaced inside [`DiagnosticsSnapshot`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UspStreamDiagnostics {
    /// `"receiver"` or `"sender"`.
    pub role: String,
    pub peer_id: String,
    pub session_id: u64,
    pub active: bool,
    /// `"UDP"`, `"QUIC"`, or `"Relay"`.
    pub transport: String,
    pub mode: String,
    pub codec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoder_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mirror_backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low_latency_active: Option<bool>,
    pub width: u32,
    pub height: u32,
    pub started_ts_ms: u64,
    pub updated_ts_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    pub startup: UspStartupTiming,
    pub latest_fps: f32,
    pub latest_bitrate_kbps: u32,
    pub latest_rtt_us: u64,
    pub latest_rtt_p99_us: u64,
    pub latest_loss_pct: f32,
    pub latest_decode_us: u64,
    pub latest_frame_prep_us: u64,
    pub latest_frame_interval_us: u64,
    pub latest_encode_wait_us: u64,
    pub latest_send_us: u64,
    pub fec_recovered: u64,
    pub frames_completed: u64,
    pub frames_dropped: u64,
    pub keyframes: u64,
    pub history_1s: Vec<UspSecondSample>,
}

/// Event kind recorded inside the always-on flight recorder and manual high-density latency traces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceEventKind {
    VideoRx,
    DesktopRx,
    VideoTx,
    InputPointerTx,
    InputButtonTx,
    InputPointerRx,
    StreamEvent,
    EdgeApproach,
    UiStall,
}

/// Single privacy-safe microsecond-timestamped trace entry captured during active recording.
///
/// Privacy invariant: NEVER contains typed characters, key names, passwords, clipboard, or pixels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TraceSample {
    pub ts_ms: u64,
    pub kind: TraceEventKind,
    pub session_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
    pub frame_id: u32,
    pub bytes: u32,
    pub is_keyframe: bool,
    /// Primary stage duration in microseconds (e.g. `decode_us` on `VideoRx`, `encode_wait_us` on `VideoTx`).
    pub stage1_us: u64,
    /// Secondary stage duration in microseconds (e.g. `frame_prep_us` on `VideoRx`, `send_us` on `VideoTx`).
    pub stage2_us: u64,
    /// Inter-event interval in microseconds (e.g. `frame_interval_us`).
    pub interval_us: u64,
    pub rtt_us: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Default for TraceSample {
    fn default() -> Self {
        Self {
            ts_ms: 0,
            kind: TraceEventKind::StreamEvent,
            session_id: 0,
            peer_id: None,
            frame_id: 0,
            bytes: 0,
            is_keyframe: false,
            stage1_us: 0,
            stage2_us: 0,
            interval_us: 0,
            rtt_us: 0,
            detail: None,
        }
    }
}

/// Compact summary of one auto-frozen or manually marked anomaly snapshot (included in
/// [`DiagnosticsSnapshot`] and diagnostic bundle `summary.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TraceAnomalySummary {
    pub id: u64,
    pub triggered_at_ms: u64,
    pub finalized_at_ms: u64,
    pub reason: String,
    pub summary: String,
    pub manual: bool,
    pub sample_count: usize,
}

/// Complete frozen black-box trace snapshot surrounding an intermittent stutter or manual mark
/// (pre-trigger 20 s + trigger + post-trigger 5 s recovery window).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TraceAnomalySnapshot {
    pub id: u64,
    pub triggered_at_ms: u64,
    pub finalized_at_ms: u64,
    pub reason: String,
    pub summary: String,
    pub manual: bool,
    pub sample_count: usize,
    pub samples: Vec<TraceSample>,
}

impl TraceAnomalySnapshot {
    pub fn to_summary(&self) -> TraceAnomalySummary {
        TraceAnomalySummary {
            id: self.id,
            triggered_at_ms: self.triggered_at_ms,
            finalized_at_ms: self.finalized_at_ms,
            reason: self.reason.clone(),
            summary: self.summary.clone(),
            manual: self.manual,
            sample_count: self.sample_count,
        }
    }
}

/// Live status of the always-on black-box flight recorder and optional manual high-density capture.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TraceStatus {
    /// `true` while an explicit high-density manual capture window (`start(secs)`) is active.
    pub active: bool,
    /// `true` when the always-on background flight recorder is armed (default `true`).
    pub always_on: bool,
    pub started_ts_ms: u64,
    pub ends_ts_ms: u64,
    pub remaining_ms: u64,
    pub sample_count: usize,
    pub capacity: usize,
    /// Number of frozen anomaly / manually marked black-box snapshots currently retained.
    pub anomaly_count: usize,
    /// Reason tag of the most recently triggered anomaly snapshot (if any).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_anomaly_reason: Option<String>,
    /// Epoch ms timestamp of the most recently triggered anomaly snapshot.
    pub last_anomaly_ts_ms: u64,
    /// `true` while an anomaly snapshot is collecting its 5-second post-trigger tail.
    pub freeze_pending: bool,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[derive(Debug, Clone)]
struct CompactTraceSample {
    ts_ms: u64,
    seq: u64,
    kind: TraceEventKind,
    session_id: u64,
    peer_slot: Option<u16>,
    frame_id: u32,
    bytes: u32,
    is_keyframe: bool,
    stage1_us: u64,
    stage2_us: u64,
    interval_us: u64,
    rtt_us: u64,
    detail: Option<Box<str>>,
}

#[derive(Debug, Clone)]
struct PendingAnomalyFreeze {
    id: u64,
    triggered_at_ms: u64,
    finalize_at_ms: u64,
    reason: String,
    summary: String,
    manual: bool,
}

#[derive(Debug)]
struct TraceRecorderState {
    next_seq: u64,
    next_anomaly_id: u64,
    peer_intern: Vec<String>,
    media_ring: VecDeque<CompactTraceSample>,
    input_ring: VecDeque<CompactTraceSample>,
    last_auto_trigger_ms: u64,
    last_anomaly_ts_ms: u64,
    last_anomaly_reason: Option<String>,
    pending_freeze: Option<PendingAnomalyFreeze>,
    anomalies: VecDeque<TraceAnomalySnapshot>,
}

impl TraceRecorderState {
    fn new() -> Self {
        Self {
            next_seq: 0,
            next_anomaly_id: 0,
            peer_intern: Vec::with_capacity(8),
            media_ring: VecDeque::with_capacity(256),
            input_ring: VecDeque::with_capacity(128),
            last_auto_trigger_ms: 0,
            last_anomaly_ts_ms: 0,
            last_anomaly_reason: None,
            pending_freeze: None,
            anomalies: VecDeque::with_capacity(MAX_TRACE_ANOMALY_SNAPSHOTS),
        }
    }

    fn intern_peer(&mut self, peer_id: Option<&str>) -> Option<u16> {
        let raw = peer_id?;
        if let Some(idx) = self.peer_intern.iter().position(|p| p == raw) {
            return u16::try_from(idx).ok();
        }
        if self.peer_intern.len() >= 64 {
            return None;
        }
        let idx = self.peer_intern.len();
        self.peer_intern.push(raw.to_owned());
        u16::try_from(idx).ok()
    }

    fn expand_sample(&self, c: &CompactTraceSample) -> TraceSample {
        TraceSample {
            ts_ms: c.ts_ms,
            kind: c.kind,
            session_id: c.session_id,
            peer_id: c
                .peer_slot
                .and_then(|idx| self.peer_intern.get(usize::from(idx)).cloned()),
            frame_id: c.frame_id,
            bytes: c.bytes,
            is_keyframe: c.is_keyframe,
            stage1_us: c.stage1_us,
            stage2_us: c.stage2_us,
            interval_us: c.interval_us,
            rtt_us: c.rtt_us,
            detail: c.detail.as_deref().map(ToOwned::to_owned),
        }
    }

    fn merged_samples_in_window(&self, min_ts_ms: u64, max_ts_ms: Option<u64>) -> Vec<TraceSample> {
        let mut combined: Vec<&CompactTraceSample> = self
            .media_ring
            .iter()
            .chain(self.input_ring.iter())
            .filter(|c| c.ts_ms >= min_ts_ms && max_ts_ms.is_none_or(|hi| c.ts_ms <= hi))
            .collect();
        combined.sort_unstable_by_key(|c| (c.ts_ms, c.seq));
        combined
            .into_iter()
            .map(|c| self.expand_sample(c))
            .collect()
    }

    fn push_sample(&mut self, mut entry: CompactTraceSample) {
        self.next_seq = self.next_seq.saturating_add(1);
        entry.seq = self.next_seq;
        let is_input = matches!(
            entry.kind,
            TraceEventKind::InputPointerTx
                | TraceEventKind::InputPointerRx
                | TraceEventKind::InputButtonTx
        );
        if is_input {
            while self.input_ring.len() >= MAX_INPUT_TRACE_SAMPLES {
                self.input_ring.pop_front();
            }
            self.input_ring.push_back(entry);
        } else {
            while self.media_ring.len() >= MAX_TRACE_SAMPLES {
                self.media_ring.pop_front();
            }
            self.media_ring.push_back(entry);
        }
    }

    fn materialize_freeze(
        &self,
        pending: &PendingAnomalyFreeze,
        now_ms: u64,
    ) -> TraceAnomalySnapshot {
        let pre_start = pending
            .triggered_at_ms
            .saturating_sub(ANOMALY_PRE_WINDOW_MS);
        let post_end = now_ms.min(pending.finalize_at_ms);
        let samples = self.merged_samples_in_window(pre_start, Some(post_end));
        TraceAnomalySnapshot {
            id: pending.id,
            triggered_at_ms: pending.triggered_at_ms,
            finalized_at_ms: post_end,
            reason: pending.reason.clone(),
            summary: pending.summary.clone(),
            manual: pending.manual,
            sample_count: samples.len(),
            samples,
        }
    }

    fn maybe_finalize_pending(&mut self, now_ms: u64, force: bool) {
        let should_finish = self
            .pending_freeze
            .as_ref()
            .is_some_and(|p| force || now_ms >= p.finalize_at_ms);
        if !should_finish {
            return;
        }
        if let Some(pending) = self.pending_freeze.take() {
            let snap = self.materialize_freeze(&pending, now_ms);
            while self.anomalies.len() >= MAX_TRACE_ANOMALY_SNAPSHOTS {
                self.anomalies.pop_front();
            }
            self.anomalies.push_back(snap);
        }
    }
}

/// Always-on split-lane black-box latency flight recorder with anomaly auto-freeze and optional
/// manual high-density capture windows.
///
/// - Media/stream/edge/stall events are always recorded into a bounded 4,096-entry ring with zero
///   hot-path heap allocations (`peer_id` interned once).
/// - Input pointer events stay on a separate 1,024-entry ring and only capture slow gaps
///   (`>= 15 ms`) unless an explicit manual capture window (`start(secs)`) is active, so 1000 Hz
///   mice incur near-zero overhead and never evict video frames.
/// - Intermittent stutters automatically arm a 5-second post-trigger tail and freeze a read-only
///   snapshot (`[t - 20s .. t + 5s]`) retained across the last 4 incidents.
#[derive(Debug)]
pub struct StreamTraceRecorder {
    always_on: AtomicBool,
    active_until_ms: AtomicU64,
    started_ts_ms: AtomicU64,
    state: OrderedMutex<TraceRecorderState>,
}

impl Default for StreamTraceRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamTraceRecorder {
    pub fn new() -> Self {
        Self {
            always_on: AtomicBool::new(true),
            active_until_ms: AtomicU64::new(0),
            started_ts_ms: AtomicU64::new(0),
            state: OrderedMutex::new(
                TraceRecorderState::new(),
                LockRank::TELEMETRY,
                "StreamTraceRecorder::state",
            ),
        }
    }

    /// Returns `true` when the always-on background flight recorder is enabled.
    #[inline]
    pub fn is_always_on(&self) -> bool {
        self.always_on.load(Ordering::Acquire)
    }

    /// Starts (or restarts) an explicit high-density manual capture window for `duration_secs`
    /// (`1..=60`) while preserving prior always-on ring context and frozen anomaly snapshots.
    pub fn start(&self, duration_secs: u64) -> TraceStatus {
        let clamped = duration_secs.clamp(1, 60);
        let now = now_epoch_ms();
        let ends = now.saturating_add(clamped.saturating_mul(1_000));
        self.started_ts_ms.store(now, Ordering::Release);
        self.active_until_ms.store(ends, Ordering::Release);
        self.status()
    }

    /// Stops an active manual high-density capture window while keeping all buffered samples and
    /// frozen anomaly snapshots ready for bundle export.
    pub fn stop(&self) -> TraceStatus {
        self.active_until_ms.store(0, Ordering::Release);
        self.status()
    }

    /// Fast hot-path check returning `true` while an explicit manual high-density capture window
    /// is running (1 atomic load when inactive).
    #[inline]
    pub fn is_active(&self) -> bool {
        let until = self.active_until_ms.load(Ordering::Acquire);
        if until == 0 {
            return false;
        }
        if now_epoch_ms() <= until {
            true
        } else {
            self.active_until_ms.store(0, Ordering::Release);
            false
        }
    }

    /// Fast hot-path filter for high-rate pointer events (`InputPointerTx` / `InputPointerRx`).
    /// Always records during manual high-density capture; in always-on mode only records when the
    /// inter-event gap reaches `ALWAYS_ON_INPUT_GAP_US` (15 ms) so smooth 1000 Hz mice take zero
    /// locks and zero allocations.
    #[inline]
    pub fn should_record_pointer(&self, interval_us: u64) -> bool {
        if self.is_active() {
            return true;
        }
        self.is_always_on() && interval_us >= ALWAYS_ON_INPUT_GAP_US
    }

    /// Zero-allocation hot-path sample recorder (interns `peer_id` without cloning a `String` per
    /// frame). Automatically records in always-on mode and finalizes any elapsed anomaly freeze.
    #[allow(clippy::too_many_arguments)]
    pub fn record_fast(
        &self,
        kind: TraceEventKind,
        session_id: u64,
        peer_id: Option<&str>,
        frame_id: u32,
        bytes: u32,
        is_keyframe: bool,
        stage1_us: u64,
        stage2_us: u64,
        interval_us: u64,
        rtt_us: u64,
        detail: Option<String>,
    ) {
        self.record_fast_at(
            0,
            kind,
            session_id,
            peer_id,
            frame_id,
            bytes,
            is_keyframe,
            stage1_us,
            stage2_us,
            interval_us,
            rtt_us,
            detail,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn record_fast_at(
        &self,
        ts_ms: u64,
        kind: TraceEventKind,
        session_id: u64,
        peer_id: Option<&str>,
        frame_id: u32,
        bytes: u32,
        is_keyframe: bool,
        stage1_us: u64,
        stage2_us: u64,
        interval_us: u64,
        rtt_us: u64,
        detail: Option<String>,
    ) {
        let manual_active = self.is_active();
        if !manual_active && !self.is_always_on() {
            return;
        }
        if !manual_active
            && matches!(
                kind,
                TraceEventKind::InputPointerTx | TraceEventKind::InputPointerRx
            )
            && interval_us < ALWAYS_ON_INPUT_GAP_US
        {
            return;
        }
        let stamp_ms = if ts_ms == 0 { now_epoch_ms() } else { ts_ms };
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.maybe_finalize_pending(stamp_ms, false);
        let peer_slot = guard.intern_peer(peer_id);
        guard.push_sample(CompactTraceSample {
            ts_ms: stamp_ms,
            seq: 0,
            kind,
            session_id,
            peer_slot,
            frame_id,
            bytes,
            is_keyframe,
            stage1_us,
            stage2_us,
            interval_us,
            rtt_us,
            detail: detail.map(String::into_boxed_str),
        });
    }

    /// Appends one sample into the appropriate split-lane ring buffer.
    pub fn record(&self, sample: TraceSample) {
        self.record_fast_at(
            sample.ts_ms,
            sample.kind,
            sample.session_id,
            sample.peer_id.as_deref(),
            sample.frame_id,
            sample.bytes,
            sample.is_keyframe,
            sample.stage1_us,
            sample.stage2_us,
            sample.interval_us,
            sample.rtt_us,
            sample.detail,
        );
    }

    /// Arms a black-box anomaly snapshot (`[t - 20s .. t + 5s]`) for an intermittent stutter or
    /// user-marked moment. Automatic triggers respect [`ANOMALY_COOLDOWN_MS`]; manual marks bypass
    /// cooldown so users can always capture subtle perceived stutters.
    ///
    /// Returns `true` when a new freeze was armed.
    pub fn trigger_anomaly(&self, reason: &str, summary: impl Into<String>, manual: bool) -> bool {
        self.trigger_anomaly_at(now_epoch_ms(), reason, summary, manual)
    }

    fn trigger_anomaly_at(
        &self,
        now_ms: u64,
        reason: &str,
        summary: impl Into<String>,
        manual: bool,
    ) -> bool {
        if !manual && !self.is_always_on() && !self.is_active() {
            return false;
        }
        let summary_str = summary.into();
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.maybe_finalize_pending(now_ms, false);
        if !manual {
            if guard.pending_freeze.is_some() {
                return false;
            }
            if guard.last_auto_trigger_ms > 0
                && now_ms.saturating_sub(guard.last_auto_trigger_ms) < ANOMALY_COOLDOWN_MS
            {
                return false;
            }
            guard.last_auto_trigger_ms = now_ms;
        } else if guard.pending_freeze.is_some() {
            // Finalize any earlier pending window before opening a fresh manual mark.
            guard.maybe_finalize_pending(now_ms, true);
        }

        guard.next_anomaly_id = guard.next_anomaly_id.saturating_add(1);
        let id = guard.next_anomaly_id;
        guard.last_anomaly_ts_ms = now_ms;
        guard.last_anomaly_reason = Some(reason.to_owned());
        guard.push_sample(CompactTraceSample {
            ts_ms: now_ms,
            seq: 0,
            kind: TraceEventKind::StreamEvent,
            session_id: 0,
            peer_slot: None,
            frame_id: 0,
            bytes: 0,
            is_keyframe: false,
            stage1_us: 0,
            stage2_us: 0,
            interval_us: 0,
            rtt_us: 0,
            detail: Some(format!("anomaly[{reason}]: {summary_str}").into_boxed_str()),
        });
        guard.pending_freeze = Some(PendingAnomalyFreeze {
            id,
            triggered_at_ms: now_ms,
            finalize_at_ms: now_ms.saturating_add(ANOMALY_POST_WINDOW_MS),
            reason: reason.to_owned(),
            summary: summary_str,
            manual,
        });
        true
    }

    /// Records a main-thread UI or OS input-hook stall reported by [`crate::watchdog`] and arms
    /// an automatic anomaly freeze.
    pub fn record_stall(&self, component: &str, elapsed_ms: u64, ongoing: bool) {
        let now_ms = now_epoch_ms();
        let detail = if ongoing {
            format!("{component} stalled in-flight {elapsed_ms}ms")
        } else {
            format!("{component} frame/callback {elapsed_ms}ms")
        };
        self.record_fast_at(
            now_ms,
            TraceEventKind::UiStall,
            0,
            None,
            0,
            0,
            false,
            elapsed_ms.saturating_mul(1_000),
            0,
            0,
            0,
            Some(detail.clone()),
        );
        let reason = if component == "input-hook" {
            "input_hook_stall"
        } else {
            "ui_main_stall"
        };
        let _ = self.trigger_anomaly_at(now_ms, reason, detail, false);
    }

    pub fn status(&self) -> TraceStatus {
        let now = now_epoch_ms();
        let until = self.active_until_ms.load(Ordering::Acquire);
        let active = until > 0 && now <= until;
        let remaining_ms = if active { until.saturating_sub(now) } else { 0 };
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.maybe_finalize_pending(now, false);
        let sample_count = guard
            .media_ring
            .len()
            .saturating_add(guard.input_ring.len());
        let anomaly_count = guard
            .anomalies
            .len()
            .saturating_add(usize::from(guard.pending_freeze.is_some()));
        TraceStatus {
            active,
            always_on: self.is_always_on(),
            started_ts_ms: self.started_ts_ms.load(Ordering::Acquire),
            ends_ts_ms: if until > 0 { until } else { 0 },
            remaining_ms,
            sample_count,
            capacity: MAX_TRACE_SAMPLES + MAX_INPUT_TRACE_SAMPLES,
            anomaly_count,
            last_anomaly_reason: guard.last_anomaly_reason.clone(),
            last_anomaly_ts_ms: guard.last_anomaly_ts_ms,
            freeze_pending: guard.pending_freeze.is_some(),
        }
    }

    pub fn snapshot_samples(&self) -> Vec<TraceSample> {
        let now = now_epoch_ms();
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.maybe_finalize_pending(now, false);
        guard.merged_samples_in_window(0, None)
    }

    /// Returns all frozen anomaly snapshots plus an up-to-the-moment preview of any in-progress
    /// post-trigger tail so exporting immediately after a stutter never misses the active incident.
    pub fn snapshot_anomalies(&self) -> Vec<TraceAnomalySnapshot> {
        self.snapshot_anomalies_at(now_epoch_ms())
    }

    fn snapshot_anomalies_at(&self, now_ms: u64) -> Vec<TraceAnomalySnapshot> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.maybe_finalize_pending(now_ms, false);
        let mut out: Vec<TraceAnomalySnapshot> = guard.anomalies.iter().cloned().collect();
        if let Some(ref pending) = guard.pending_freeze {
            out.push(guard.materialize_freeze(pending, now_ms));
        }
        out
    }

    /// Compact summary list of frozen/pending anomalies suitable for [`DiagnosticsSnapshot`].
    pub fn anomaly_summaries(&self) -> Vec<TraceAnomalySummary> {
        let now = now_epoch_ms();
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.maybe_finalize_pending(now, false);
        let mut out: Vec<TraceAnomalySummary> = guard
            .anomalies
            .iter()
            .map(TraceAnomalySnapshot::to_summary)
            .collect();
        if let Some(ref pending) = guard.pending_freeze {
            let pre_start = pending
                .triggered_at_ms
                .saturating_sub(ANOMALY_PRE_WINDOW_MS);
            let count = guard
                .media_ring
                .iter()
                .chain(guard.input_ring.iter())
                .filter(|c| c.ts_ms >= pre_start)
                .count();
            out.push(TraceAnomalySummary {
                id: pending.id,
                triggered_at_ms: pending.triggered_at_ms,
                finalized_at_ms: now,
                reason: pending.reason.clone(),
                summary: pending.summary.clone(),
                manual: pending.manual,
                sample_count: count,
            });
        }
        out
    }
}

/// Shared registry collecting live/recent USP sender & receiver diagnostics plus always-on trace.
#[derive(Debug)]
pub struct UspDiagnosticsRegistry {
    streams: OrderedMutex<VecDeque<UspStreamDiagnostics>>,
    trace: Arc<StreamTraceRecorder>,
}

impl Default for UspDiagnosticsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl UspDiagnosticsRegistry {
    pub fn new() -> Self {
        Self {
            streams: OrderedMutex::new(
                VecDeque::with_capacity(MAX_USP_STREAM_DIAG_ENTRIES),
                LockRank::TELEMETRY,
                "UspDiagnosticsRegistry::streams",
            ),
            trace: Arc::new(StreamTraceRecorder::new()),
        }
    }

    pub fn trace(&self) -> &StreamTraceRecorder {
        &self.trace
    }

    pub fn trace_arc(&self) -> Arc<StreamTraceRecorder> {
        Arc::clone(&self.trace)
    }

    /// Registers a new active USP stream (evicting oldest inactive entries past capacity).
    pub fn register_stream(&self, mut entry: UspStreamDiagnostics) {
        let now = now_epoch_ms();
        if entry.started_ts_ms == 0 {
            entry.started_ts_ms = now;
        }
        entry.updated_ts_ms = now;
        entry.active = true;
        let mut guard = self
            .streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|s| !(s.role == entry.role && s.session_id == entry.session_id));
        while guard.len() >= MAX_USP_STREAM_DIAG_ENTRIES {
            if let Some(pos) = guard.iter().position(|s| !s.active) {
                guard.remove(pos);
            } else {
                guard.pop_front();
            }
        }
        guard.push_back(entry);
    }

    /// Updates live stats and appends a 1-second rolling history sample (capped at 60 seconds).
    #[allow(clippy::too_many_arguments)]
    pub fn update_stream_sample(
        &self,
        role: &str,
        session_id: u64,
        mut sample: UspSecondSample,
        frames_completed: u64,
        frames_dropped: u64,
        keyframes: u64,
        push_history: bool,
    ) {
        let mut guard = self
            .streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = guard
            .iter_mut()
            .rev()
            .find(|s| s.role == role && s.session_id == session_id)
        else {
            return;
        };
        let ts_ms = if sample.ts_ms > 0 {
            sample.ts_ms
        } else {
            now_epoch_ms()
        };
        sample.ts_ms = ts_ms;
        entry.updated_ts_ms = ts_ms;
        entry.latest_fps = sample.fps;
        entry.latest_bitrate_kbps = sample.bitrate_kbps;
        entry.latest_rtt_us = sample.rtt_us;
        entry.latest_rtt_p99_us = sample.rtt_p99_us;
        entry.latest_loss_pct = sample.loss_pct;
        entry.latest_decode_us = sample.decode_us;
        entry.latest_frame_prep_us = sample.frame_prep_us;
        entry.latest_frame_interval_us = sample.frame_interval_us;
        entry.latest_encode_wait_us = sample.encode_wait_us;
        entry.latest_send_us = sample.send_us;
        entry.fec_recovered = sample.fec_recovered;
        entry.frames_completed = frames_completed;
        entry.frames_dropped = frames_dropped;
        entry.keyframes = keyframes;
        if push_history {
            if entry.history_1s.len() >= USP_HISTORY_RING_CAPACITY {
                let overflow = entry.history_1s.len() + 1 - USP_HISTORY_RING_CAPACITY;
                entry.history_1s.drain(0..overflow);
            }
            entry.history_1s.push(sample);
        }
    }

    /// Updates startup timing milestones for an existing USP stream.
    pub fn update_startup_timing(
        &self,
        role: &str,
        session_id: u64,
        update: impl FnOnce(&mut UspStartupTiming),
    ) {
        let mut guard = self
            .streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard
            .iter_mut()
            .rev()
            .find(|s| s.role == role && s.session_id == session_id)
        {
            update(&mut entry.startup);
            entry.updated_ts_ms = now_epoch_ms();
        }
    }

    /// Marks an existing USP stream as finished while preserving its final metrics & 60s history.
    pub fn mark_stream_stopped(&self, role: &str, session_id: u64, reason: Option<String>) {
        let mut guard = self
            .streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard
            .iter_mut()
            .rev()
            .find(|s| s.role == role && s.session_id == session_id)
        {
            entry.active = false;
            entry.updated_ts_ms = now_epoch_ms();
            if reason.is_some() {
                entry.stop_reason = reason;
            }
        }
    }

    pub fn snapshot_streams(&self) -> Vec<UspStreamDiagnostics> {
        self.streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }
}

/// Serializable diagnostics snapshot exposed via `HubCommand::GetDiagnostics` and `IpcCommand::Diagnostics`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiagnosticsSnapshot {
    pub local_device_id: String,
    pub os: String,
    pub app_version: String,
    pub uptime_ms: u64,
    pub connected_peers: usize,
    pub ring_capacity: usize,
    pub total_events_recorded: u64,
    pub counters: TelemetryCounters,
    pub capture: CaptureDiagnostics,
    pub injector: InjectorDiagnostics,
    pub windows_elevated: WindowsElevatedInputStatus,
    pub log_file_path: Option<String>,
    pub peer_rtt: Vec<PeerRttStats>,
    pub usp_streams: Vec<UspStreamDiagnostics>,
    pub trace_status: TraceStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trace_anomalies: Vec<TraceAnomalySummary>,
    pub recent_events: Vec<FlightEvent>,
}

impl Default for DiagnosticsSnapshot {
    fn default() -> Self {
        Self::idle("", 0)
    }
}

impl DiagnosticsSnapshot {
    /// Constructs an empty idle snapshot when no `DeskHubRuntime` is currently active.
    pub fn idle(local_device_id: impl Into<String>, connected_peers: usize) -> Self {
        Self {
            local_device_id: local_device_id.into(),
            os: std::env::consts::OS.to_owned(),
            app_version: APP_VERSION.to_owned(),
            uptime_ms: 0,
            connected_peers,
            ring_capacity: DEFAULT_FLIGHT_RING_CAPACITY,
            total_events_recorded: 0,
            counters: TelemetryCounters::default(),
            capture: CaptureDiagnostics::default(),
            injector: InjectorDiagnostics::default(),
            windows_elevated: WindowsElevatedInputStatus::default(),
            log_file_path: None,
            peer_rtt: Vec::new(),
            usp_streams: Vec::new(),
            trace_status: TraceStatus::default(),
            trace_anomalies: Vec::new(),
            recent_events: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct RttAccumulator {
    min_ms: f64,
    max_ms: f64,
    last_ms: f64,
    samples: u64,
}

impl RttAccumulator {
    fn new(rtt_ms: f64) -> Self {
        Self {
            min_ms: rtt_ms,
            max_ms: rtt_ms,
            last_ms: rtt_ms,
            samples: 1,
        }
    }

    fn observe(&mut self, rtt_ms: f64) {
        if !rtt_ms.is_finite() || rtt_ms < 0.0 {
            return;
        }
        self.last_ms = rtt_ms;
        self.min_ms = self.min_ms.min(rtt_ms);
        self.max_ms = self.max_ms.max(rtt_ms);
        self.samples = self.samples.saturating_add(1);
    }
}

/// Live metadata for an active peer passed into [`FlightRecorder::snapshot`].
#[derive(Debug, Clone, Copy)]
pub struct ActivePeerRttInput<'a> {
    pub peer_id: &'a str,
    pub remote_addr: &'a str,
    pub is_outbound: bool,
    pub current_rtt_ms: f64,
}

/// Fixed-capacity in-process telemetry ring buffer + runtime counters.
#[derive(Debug)]
pub struct FlightRecorder {
    capacity: usize,
    next_seq: u64,
    events: VecDeque<FlightEvent>,
    counters: TelemetryCounters,
    interval_pointer_rx_max_gap_ms: u64,
    bulk_bytes_tx_atomic: Arc<AtomicU64>,
    rtt_stats: HashMap<String, RttAccumulator>,
}

impl Default for FlightRecorder {
    fn default() -> Self {
        Self::with_default_capacity()
    }
}

impl FlightRecorder {
    /// Creates a new [`FlightRecorder`] with the default 256-slot ring buffer.
    pub fn with_default_capacity() -> Self {
        Self::new(DEFAULT_FLIGHT_RING_CAPACITY)
    }

    /// Creates a new [`FlightRecorder`] bounded to at most `capacity` buffered events.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            next_seq: 0,
            events: VecDeque::with_capacity(capacity),
            counters: TelemetryCounters::default(),
            interval_pointer_rx_max_gap_ms: 0,
            bulk_bytes_tx_atomic: Arc::new(AtomicU64::new(0)),
            rtt_stats: HashMap::new(),
        }
    }

    /// Returns a shared atomic counter incremented by spawned async bulk send tasks.
    pub fn bulk_bytes_tx_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.bulk_bytes_tx_atomic)
    }

    /// Returns the fixed maximum number of events retained in the ring buffer.
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the number of events currently buffered (always `<= capacity`).
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Returns `true` if no events are currently buffered.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Records a bounded structured event into the ring buffer, evicting the oldest entry if full.
    pub fn record_event(
        &mut self,
        ts_ms: u64,
        kind: FlightEventKind,
        peer_id: Option<&str>,
        detail: impl Into<String>,
    ) {
        self.next_seq = self.next_seq.saturating_add(1);
        if self.capacity == 0 {
            return;
        }
        while self.events.len() >= self.capacity {
            self.events.pop_front();
        }
        let event = FlightEvent {
            seq: self.next_seq,
            ts_ms,
            kind,
            peer_id: peer_id.map(ToOwned::to_owned),
            detail: detail.into(),
        };
        crate::crash::record_crash_breadcrumb(&event);
        self.events.push_back(event);
    }

    /// Increments the outgoing unreliable datagram counter (hot-path, zero-alloc).
    pub fn inc_datagrams_tx(&mut self) {
        self.counters.datagrams_tx = self.counters.datagrams_tx.saturating_add(1);
    }

    /// Increments the outgoing unreliable datagram send-error counter (hot-path, zero-alloc).
    pub fn inc_datagrams_tx_error(&mut self) {
        self.counters.datagrams_tx_errors = self.counters.datagrams_tx_errors.saturating_add(1);
    }

    /// Increments the incoming unreliable datagram counter (hot-path, zero-alloc).
    pub fn inc_datagrams_rx(&mut self) {
        self.counters.datagrams_rx = self.counters.datagrams_rx.saturating_add(1);
    }

    /// Increments the incoming unreliable datagram counter by `count` (used for coalesced bursts).
    pub fn inc_datagrams_rx_by(&mut self, count: u64) {
        self.counters.datagrams_rx = self.counters.datagrams_rx.saturating_add(count);
    }

    /// Increments outgoing pointer datagram count (`PointerDelta` / `PointerWarp`).
    pub fn inc_pointer_tx(&mut self) {
        self.counters.pointer_tx_frames = self.counters.pointer_tx_frames.saturating_add(1);
    }

    /// Increments incoming pointer datagram count and updates coalescing & inter-arrival gap stats.
    pub fn record_pointer_rx(&mut self, merged_count: usize, gap_ms: Option<u64>) {
        self.counters.pointer_rx_frames = self
            .counters
            .pointer_rx_frames
            .saturating_add(merged_count as u64);
        if merged_count > 1 {
            self.counters.pointer_rx_coalesced_batches =
                self.counters.pointer_rx_coalesced_batches.saturating_add(1);
            self.counters.pointer_rx_coalesced_events = self
                .counters
                .pointer_rx_coalesced_events
                .saturating_add(merged_count as u64);
        }
        if let Some(gap) = gap_ms
            && gap <= 500
        {
            if gap > self.counters.pointer_rx_max_gap_ms {
                self.counters.pointer_rx_max_gap_ms = gap;
            }
            if gap > self.interval_pointer_rx_max_gap_ms {
                self.interval_pointer_rx_max_gap_ms = gap;
            }
        }
    }

    /// Returns and resets the maximum incoming pointer inter-arrival gap observed in the current
    /// periodic reporting window (distinct from the lifetime maximum in [`TelemetryCounters`]).
    pub const fn take_interval_pointer_rx_max_gap_ms(&mut self) -> u64 {
        let v = self.interval_pointer_rx_max_gap_ms;
        self.interval_pointer_rx_max_gap_ms = 0;
        v
    }

    /// Returns a read-only view of current monotonic counters.
    pub const fn counters(&self) -> &TelemetryCounters {
        &self.counters
    }

    /// Records an input coalescing batch when `merged_count > 1` consecutive events were folded.
    pub fn record_coalesced_batch(&mut self, merged_count: usize) {
        if merged_count > 1 {
            self.counters.coalesced_input_batches =
                self.counters.coalesced_input_batches.saturating_add(1);
            self.counters.coalesced_input_events = self
                .counters
                .coalesced_input_events
                .saturating_add(merged_count as u64);
        }
    }

    /// Records a stale out-of-order `PointerWarp` dropped by the monotonic sequence guard.
    pub fn record_stale_warp_dropped(&mut self, ts_ms: u64, peer_id: &str, seq: u32) {
        self.counters.stale_warps_dropped = self.counters.stale_warps_dropped.saturating_add(1);
        self.record_event(
            ts_ms,
            FlightEventKind::StaleWarpDropped,
            Some(peer_id),
            format!("dropped stale PointerWarp seq={seq}"),
        );
    }

    /// Records a slow-peer backpressure eviction.
    pub fn record_slow_peer_eviction(&mut self, ts_ms: u64, peer_id: &str, reason: &str) {
        self.counters.slow_peer_evictions = self.counters.slow_peer_evictions.saturating_add(1);
        self.record_event(
            ts_ms,
            FlightEventKind::SlowPeerEvicted,
            Some(peer_id),
            reason.to_owned(),
        );
    }

    /// Records a deterministic simultaneous-connect glare tie-break resolution.
    pub fn record_glare_resolved(
        &mut self,
        ts_ms: u64,
        peer_id: &str,
        detail: impl Into<String>,
    ) {
        self.counters.glare_tie_breaks_resolved =
            self.counters.glare_tie_breaks_resolved.saturating_add(1);
        self.record_event(ts_ms, FlightEventKind::GlareResolved, Some(peer_id), detail);
    }

    /// Records receiver-side self-healing of drifted modifier keys via `ModifierSync`.
    pub fn record_modifier_healing(
        &mut self,
        ts_ms: u64,
        peer_id: &str,
        healed_count: u64,
        mask: u8,
    ) {
        if healed_count == 0 {
            return;
        }
        self.counters.modifier_healings = self
            .counters
            .modifier_healings
            .saturating_add(healed_count);
        self.record_event(
            ts_ms,
            FlightEventKind::ModifierHealed,
            Some(peer_id),
            format!("released {healed_count} drifted modifier(s) (sync mask=0x{mask:02x})"),
        );
    }

    /// Records a live display topology / DPI / resolution update.
    pub fn record_display_update(&mut self, ts_ms: u64, device_id: &str, display: DisplaySpec) {
        self.counters.display_updates = self.counters.display_updates.saturating_add(1);
        self.record_event(
            ts_ms,
            FlightEventKind::DisplayUpdated,
            Some(device_id),
            format!(
                "{}x{}px ({:.0}x{:.0}mm, scale={:.2})",
                display.pixel_width,
                display.pixel_height,
                display.physical_width_mm,
                display.physical_height_mm,
                display.scale_factor
            ),
        );
    }

    /// Records completed incoming bulk payload bytes.
    pub fn record_bulk_rx(&mut self, ts_ms: u64, peer_id: &str, bytes: u64, kind: &str) {
        self.counters.bulk_bytes_rx = self.counters.bulk_bytes_rx.saturating_add(bytes);
        self.record_event(
            ts_ms,
            FlightEventKind::BulkCompleted,
            Some(peer_id),
            format!("rx {kind} ({bytes} B)"),
        );
    }

    /// Increments the local slide-edge approach start counter (`0 -> >0` transition).
    pub fn inc_edge_approach_start(&mut self) {
        self.counters.edge_approach_starts = self.counters.edge_approach_starts.saturating_add(1);
    }

    /// Records an interrupted/reset edge approach before slide entry (e.g. micro-jitter,
    /// diagonal drift overflow, corner guard, or cooldown bounce).
    pub fn record_edge_approach_reset(
        &mut self,
        ts_ms: u64,
        peer_id: &str,
        detail: impl Into<String>,
    ) {
        self.counters.edge_approach_resets = self.counters.edge_approach_resets.saturating_add(1);
        self.record_event(
            ts_ms,
            FlightEventKind::EdgeApproach,
            Some(peer_id),
            detail,
        );
    }

    /// Records a UI edge-preheat glow window lifecycle anomaly (e.g. forced close+reopen due to
    /// mismatched monitor bounds or non-entry close).
    pub fn record_edge_glow_event(
        &mut self,
        ts_ms: u64,
        reopen: bool,
        detail: impl Into<String>,
    ) {
        if reopen {
            self.counters.edge_glow_reopens = self.counters.edge_glow_reopens.saturating_add(1);
        }
        self.record_event(ts_ms, FlightEventKind::EdgeApproach, None, detail);
    }

    /// Records a bulk stream receive error.
    pub fn record_bulk_error(&mut self, ts_ms: u64, peer_id: &str, error: &str) {
        self.counters.bulk_errors = self.counters.bulk_errors.saturating_add(1);
        self.record_event(
            ts_ms,
            FlightEventKind::BulkError,
            Some(peer_id),
            error.to_owned(),
        );
    }

    /// Observes a new RTT sample (milliseconds) for `peer_id`.
    pub fn observe_peer_rtt(&mut self, peer_id: &str, rtt_ms: f64) {
        if !rtt_ms.is_finite() || rtt_ms < 0.0 {
            return;
        }
        if let Some(acc) = self.rtt_stats.get_mut(peer_id) {
            acc.observe(rtt_ms);
        } else {
            self.rtt_stats
                .insert(peer_id.to_owned(), RttAccumulator::new(rtt_ms));
        }
    }

    /// Clears RTT accumulator state when a peer disconnects.
    pub fn remove_peer_rtt(&mut self, peer_id: &str) {
        self.rtt_stats.remove(peer_id);
    }

    /// Builds a serializable diagnostics snapshot combining counters, RTT stats, and recent ring events.
    pub fn snapshot(
        &self,
        local_device_id: &str,
        uptime_ms: u64,
        active_peers: &[ActivePeerRttInput<'_>],
    ) -> DiagnosticsSnapshot {
        let mut counters = self.counters.clone();
        counters.bulk_bytes_tx = counters
            .bulk_bytes_tx
            .saturating_add(self.bulk_bytes_tx_atomic.load(Ordering::Relaxed));
        let wd = crate::watchdog::watchdog_counters_snapshot();
        counters.ui_stall_events = counters.ui_stall_events.max(wd.ui_stall_events);
        counters.ui_max_stall_ms = counters.ui_max_stall_ms.max(wd.ui_max_stall_ms);
        counters.hook_stall_events = counters.hook_stall_events.max(wd.hook_stall_events);
        counters.hook_max_stall_ms = counters.hook_max_stall_ms.max(wd.hook_max_stall_ms);

        let mut peer_rtt: Vec<PeerRttStats> = active_peers
            .iter()
            .map(|p| {
                if let Some(acc) = self.rtt_stats.get(p.peer_id) {
                    PeerRttStats {
                        peer_id: p.peer_id.to_owned(),
                        remote_addr: p.remote_addr.to_owned(),
                        is_outbound: p.is_outbound,
                        rtt_ms: p.current_rtt_ms,
                        min_rtt_ms: acc.min_ms.min(p.current_rtt_ms),
                        max_rtt_ms: acc.max_ms.max(p.current_rtt_ms),
                        samples: acc.samples,
                    }
                } else {
                    PeerRttStats {
                        peer_id: p.peer_id.to_owned(),
                        remote_addr: p.remote_addr.to_owned(),
                        is_outbound: p.is_outbound,
                        rtt_ms: p.current_rtt_ms,
                        min_rtt_ms: p.current_rtt_ms,
                        max_rtt_ms: p.current_rtt_ms,
                        samples: 1,
                    }
                }
            })
            .collect();
        peer_rtt.sort_by(|a, b| a.peer_id.cmp(&b.peer_id));

        DiagnosticsSnapshot {
            local_device_id: local_device_id.to_owned(),
            os: std::env::consts::OS.to_owned(),
            app_version: APP_VERSION.to_owned(),
            uptime_ms,
            connected_peers: active_peers.len(),
            ring_capacity: self.capacity,
            total_events_recorded: self.next_seq,
            counters,
            capture: CaptureDiagnostics::default(),
            injector: InjectorDiagnostics::default(),
            windows_elevated: WindowsElevatedInputStatus::default(),
            log_file_path: None,
            peer_rtt,
            usp_streams: Vec::new(),
            trace_status: TraceStatus::default(),
            trace_anomalies: Vec::new(),
            recent_events: self.events.iter().cloned().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flight_recorder_ring_buffer_is_strictly_bounded_and_evicts_oldest() {
        let mut rec = FlightRecorder::new(16);
        for i in 0..100u64 {
            rec.record_event(
                i * 10,
                FlightEventKind::FocusChanged,
                Some("peer-a"),
                format!("event-{i}"),
            );
            assert!(rec.len() <= 16, "ring length must never exceed capacity");
        }
        assert_eq!(rec.len(), 16);

        let snap = rec.snapshot("local-win", 1_000, &[]);
        assert_eq!(snap.ring_capacity, 16);
        assert_eq!(snap.total_events_recorded, 100);
        assert_eq!(snap.recent_events.len(), 16);
        // Oldest 84 events evicted -> first remaining is seq 85 (event-84), last is seq 100 (event-99).
        assert_eq!(snap.recent_events.first().unwrap().seq, 85);
        assert_eq!(snap.recent_events.first().unwrap().detail, "event-84");
        assert_eq!(snap.recent_events.last().unwrap().seq, 100);
        assert_eq!(snap.recent_events.last().unwrap().detail, "event-99");
    }

    #[test]
    fn flight_recorder_tracks_all_counters_rtt_and_serde_roundtrip() {
        let mut rec = FlightRecorder::with_default_capacity();
        assert_eq!(rec.capacity(), DEFAULT_FLIGHT_RING_CAPACITY);

        rec.inc_datagrams_tx();
        rec.inc_datagrams_tx();
        rec.inc_datagrams_rx();
        rec.record_coalesced_batch(1); // single event is not a coalesced batch
        rec.record_coalesced_batch(5);
        rec.record_stale_warp_dropped(10, "peer-a", 7);
        rec.record_slow_peer_eviction(20, "peer-slow", "slow peer control backpressure");
        rec.record_glare_resolved(30, "peer-b", "kept outbound winner");
        rec.record_modifier_healing(40, "peer-a", 2, 0x01);
        rec.record_display_update(
            50,
            "peer-a",
            DisplaySpec::from_diagonal_inches(2560, 1440, 27.0, 1.5),
        );
        rec.record_bulk_rx(60, "peer-a", 4096, "shelf_file");
        rec.record_bulk_error(70, "peer-a", "checksum mismatch");
        rec.bulk_bytes_tx_counter()
            .fetch_add(8192, Ordering::Relaxed);
        rec.observe_peer_rtt("peer-a", 2.5);
        rec.observe_peer_rtt("peer-a", 1.2);
        rec.observe_peer_rtt("peer-a", 4.8);

        let snap = rec.snapshot(
            "local-win",
            500,
            &[ActivePeerRttInput {
                peer_id: "peer-a",
                remote_addr: "192.168.1.20:54466",
                is_outbound: true,
                current_rtt_ms: 2.0,
            }],
        );
        assert_eq!(snap.counters.datagrams_tx, 2);
        assert_eq!(snap.counters.datagrams_rx, 1);
        assert_eq!(snap.counters.coalesced_input_batches, 1);
        assert_eq!(snap.counters.coalesced_input_events, 5);
        assert_eq!(snap.counters.stale_warps_dropped, 1);
        assert_eq!(snap.counters.slow_peer_evictions, 1);
        assert_eq!(snap.counters.glare_tie_breaks_resolved, 1);
        assert_eq!(snap.counters.modifier_healings, 2);
        assert_eq!(snap.counters.display_updates, 1);
        assert_eq!(snap.counters.bulk_bytes_rx, 4096);
        assert_eq!(snap.counters.bulk_bytes_tx, 8192);
        assert_eq!(snap.counters.bulk_errors, 1);
        assert_eq!(snap.peer_rtt.len(), 1);
        assert_eq!(snap.peer_rtt[0].samples, 3);
        assert!((snap.peer_rtt[0].min_rtt_ms - 1.2).abs() < 1e-6);
        assert!((snap.peer_rtt[0].max_rtt_ms - 4.8).abs() < 1e-6);

        let json = serde_json::to_string(&snap).expect("serialize diagnostics");
        let parsed: DiagnosticsSnapshot =
            serde_json::from_str(&json).expect("deserialize diagnostics");
        assert_eq!(parsed, snap);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn usp_diagnostics_registry_bounds_history_and_tracks_startup_and_trace() {
        let reg = UspDiagnosticsRegistry::new();
        reg.register_stream(UspStreamDiagnostics {
            role: "receiver".to_owned(),
            peer_id: "android-1".to_owned(),
            session_id: 77,
            transport: "UDP".to_owned(),
            mode: "极速视频".to_owned(),
            codec: "H264".to_owned(),
            width: 864,
            height: 1920,
            ..UspStreamDiagnostics::default()
        });
        reg.update_startup_timing("receiver", 77, |s| {
            s.offer_to_accept_ms = 42;
            s.accept_to_first_frame_ms = 35;
            s.offer_to_first_frame_ms = 77;
        });
        for sec in 0..80u64 {
            reg.update_stream_sample(
                "receiver",
                77,
                UspSecondSample {
                    ts_ms: 1000 + sec * 1000,
                    fps: 60.0,
                    bitrate_kbps: 4500,
                    rtt_us: 2100,
                    decode_us: 1800,
                    frame_prep_us: 250,
                    frame_interval_us: 16_666,
                    ..UspSecondSample::default()
                },
                sec + 1,
                0,
                1,
                true,
            );
        }
        let streams = reg.snapshot_streams();
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].history_1s.len(), USP_HISTORY_RING_CAPACITY);
        assert_eq!(streams[0].history_1s.first().unwrap().ts_ms, 21_000);
        assert_eq!(streams[0].startup.offer_to_first_frame_ms, 77);

        // Always-on background flight recorder captures VideoRx immediately without manual start,
        // while skipping smooth high-rate pointer events (< 15 ms gap) until manual capture starts.
        assert!(!reg.trace().is_active());
        assert!(reg.trace().is_always_on());
        reg.trace().record(TraceSample {
            kind: TraceEventKind::VideoRx,
            frame_id: 1,
            ..TraceSample::default()
        });
        reg.trace().record(TraceSample {
            kind: TraceEventKind::InputPointerRx,
            interval_us: 4_000,
            ..TraceSample::default()
        });
        reg.trace().record(TraceSample {
            kind: TraceEventKind::InputPointerRx,
            interval_us: 25_000,
            ..TraceSample::default()
        });
        assert_eq!(reg.trace().snapshot_samples().len(), 2);

        // Manual high-density window preserves prior always-on samples and records smooth pointers.
        let status = reg.trace().start(15);
        assert!(status.active);
        assert!(status.always_on);
        reg.trace().record(TraceSample {
            kind: TraceEventKind::VideoRx,
            session_id: 77,
            frame_id: 2,
            stage1_us: 1400,
            stage2_us: 210,
            interval_us: 16_500,
            rtt_us: 2200,
            ..TraceSample::default()
        });
        reg.trace().record(TraceSample {
            kind: TraceEventKind::InputPointerRx,
            interval_us: 2_000,
            ..TraceSample::default()
        });
        assert_eq!(reg.trace().snapshot_samples().len(), 4);
        let stopped = reg.trace().stop();
        assert!(!stopped.active);
        assert!(stopped.always_on);
        assert_eq!(stopped.sample_count, 4);

        // Passing ts_ms == 0 must stamp current epoch ms on the stored history sample.
        reg.update_stream_sample(
            "receiver",
            77,
            UspSecondSample {
                ts_ms: 0,
                fps: 59.5,
                ..UspSecondSample::default()
            },
            100,
            0,
            2,
            true,
        );
        let latest = reg.snapshot_streams();
        assert!(
            latest[0].history_1s.last().unwrap().ts_ms > 0,
            "history_1s sample ts_ms must be stamped automatically when 0"
        );
    }

    #[test]
    fn trace_split_lane_isolates_media_from_input_and_interns_peer_ids() {
        let rec = StreamTraceRecorder::new();
        assert!(rec.is_always_on());
        assert!(!rec.is_active());
        assert!(!rec.should_record_pointer(ALWAYS_ON_INPUT_GAP_US - 1));
        assert!(rec.should_record_pointer(ALWAYS_ON_INPUT_GAP_US));

        for frame_id in 1..=10u32 {
            rec.record_fast_at(
                10_000 + u64::from(frame_id) * 16,
                TraceEventKind::VideoRx,
                42,
                Some("win-desk"),
                frame_id,
                4_096,
                frame_id == 1,
                1_200,
                300,
                16_600,
                2_000,
                None,
            );
        }

        // Flood 2,000 slow-gap pointer samples into the input lane; media frames must survive intact.
        for i in 0..2_000u64 {
            rec.record_fast_at(
                20_000 + i * 20,
                TraceEventKind::InputPointerRx,
                0,
                Some("win-desk"),
                0,
                1,
                false,
                0,
                0,
                ALWAYS_ON_INPUT_GAP_US + 5_000,
                0,
                None,
            );
        }

        let samples = rec.snapshot_samples();
        let media_count = samples
            .iter()
            .filter(|s| s.kind == TraceEventKind::VideoRx)
            .count();
        let input_count = samples
            .iter()
            .filter(|s| s.kind == TraceEventKind::InputPointerRx)
            .count();
        assert_eq!(media_count, 10, "input flood must never evict VideoRx lane");
        assert_eq!(
            input_count, MAX_INPUT_TRACE_SAMPLES,
            "input lane must remain bounded at MAX_INPUT_TRACE_SAMPLES"
        );
        assert!(
            samples
                .iter()
                .all(|s| s.peer_id.as_deref() == Some("win-desk")),
            "interned peer_id must round-trip accurately"
        );

        let _ = rec.start(10);
        assert!(rec.should_record_pointer(500));
        let _ = rec.stop();
        assert!(!rec.should_record_pointer(500));
    }

    #[test]
    fn trace_anomaly_freezer_captures_window_enforces_cooldown_and_bounds_slots() {
        let rec = StreamTraceRecorder::new();

        // Populate pre-window and too-old samples.
        for (fid, ts) in [(1, 10_000u64), (2, 25_000), (3, 35_000), (4, 40_000)] {
            rec.record_fast_at(
                ts,
                TraceEventKind::VideoRx,
                7,
                Some("peer-a"),
                fid,
                1000,
                false,
                1000,
                200,
                16_600,
                1500,
                None,
            );
        }

        assert!(rec.trigger_anomaly_at(40_000, "rx_frame_stall", "gap=220ms", false));
        // Second automatic trigger while post-window is still open must be ignored.
        assert!(!rec.trigger_anomaly_at(42_000, "rx_frame_stall", "dup", false));

        // Immediate preview during pending post-window still exposes the active incident.
        rec.record_fast_at(
            42_000,
            TraceEventKind::VideoRx,
            7,
            Some("peer-a"),
            5,
            1000,
            false,
            1000,
            200,
            16_600,
            1500,
            None,
        );
        let preview = rec.snapshot_anomalies_at(42_500);
        assert_eq!(preview.len(), 1);
        assert_eq!(preview[0].reason, "rx_frame_stall");
        assert!(preview[0].samples.iter().any(|s| s.frame_id == 5));
        assert!(
            !preview[0].samples.iter().any(|s| s.frame_id == 1),
            "sample older than t - 20s must be excluded"
        );

        // Post-window sample inside [40_000..=45_000], then a later sample at 46_000 triggers finalize.
        rec.record_fast_at(
            44_500,
            TraceEventKind::VideoRx,
            7,
            Some("peer-a"),
            6,
            1000,
            false,
            1000,
            200,
            16_600,
            1500,
            None,
        );
        rec.record_fast_at(
            46_000,
            TraceEventKind::VideoRx,
            7,
            Some("peer-a"),
            7,
            1000,
            false,
            1000,
            200,
            16_600,
            1500,
            None,
        );
        let finalized = rec.snapshot_anomalies_at(46_000);
        assert_eq!(finalized.len(), 1);
        assert_eq!(finalized[0].finalized_at_ms, 45_000);
        assert!(finalized[0].samples.iter().any(|s| s.frame_id == 6));
        assert!(
            !finalized[0].samples.iter().any(|s| s.frame_id == 7),
            "sample after t + 5s post-window must be excluded"
        );

        // Auto-trigger within 30s cooldown is suppressed, while manual mark bypasses cooldown.
        assert!(!rec.trigger_anomaly_at(65_000, "rx_slow_decode", "blocked", false));
        assert!(rec.trigger_anomaly_at(65_000, "manual_mark", "user felt jank", true));

        // Exceeding MAX_TRACE_ANOMALY_SNAPSHOTS evicts oldest incidents.
        for idx in 0..5u64 {
            assert!(rec.trigger_anomaly_at(
                75_000 + idx * 10_000,
                "manual_mark",
                format!("mark #{idx}"),
                true
            ));
        }
        let all = rec.snapshot_anomalies_at(200_000);
        assert_eq!(all.len(), MAX_TRACE_ANOMALY_SNAPSHOTS);

        // Watchdog stall hook records UiStall and arms automatic anomaly freeze.
        let stall_rec = StreamTraceRecorder::new();
        stall_rec.record_stall("ui-main", 210, false);
        let stall_samples = stall_rec.snapshot_samples();
        assert!(
            stall_samples
                .iter()
                .any(|s| s.kind == TraceEventKind::UiStall && s.stage1_us == 210_000)
        );
        let stall_anomalies = stall_rec.snapshot_anomalies();
        assert_eq!(stall_anomalies.len(), 1);
        assert_eq!(stall_anomalies[0].reason, "ui_main_stall");
    }
}
