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
use unbezel_transport::{
    CandidateOrigin, NatMappingBehavior, NatProfile, P2pBundleTelemetry, PortMapProtocol,
    PunchStrategy, TransportPathKind,
};

/// Default bounded event ring buffer size for [`FlightRecorder`].
pub const DEFAULT_FLIGHT_RING_CAPACITY: usize = 256;
/// Maximum 1-second rolling USP telemetry samples retained per stream (60 seconds).
pub const USP_HISTORY_RING_CAPACITY: usize = 60;
/// Maximum concurrent/recent USP stream records retained in [`UspDiagnosticsRegistry`].
pub const MAX_USP_STREAM_DIAG_ENTRIES: usize = 8;
/// Maximum recent cross-WAN P2P upgrade attempts retained in [`P2pDiagnosticsSummary`].
pub const MAX_P2P_DIAG_ATTEMPTS: usize = 24;
/// Maximum distinct per-peer buckets retained before folding oldest/smallest inactive peers into
/// [`UspTrafficSummary::overflow`]. Active peers are always prioritized.
pub const MAX_USP_TRAFFIC_PEERS: usize = 256;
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
    P2pUpgrade,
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

/// Per-peer QUIC RTT & active transport path summary included in [`DiagnosticsSnapshot`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerRttStats {
    pub peer_id: String,
    pub remote_addr: String,
    pub is_outbound: bool,
    pub rtt_ms: f64,
    pub min_rtt_ms: f64,
    pub max_rtt_ms: f64,
    pub samples: u64,
    /// Fine-grained live transport path (`direct_lan`, `direct_wan_ipv6`, `direct_wan_ipv4`, `relay`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_kind: Option<TransportPathKind>,
    /// Whether Control Protocol v4 `WAN_P2P_SYMMETRIC_V2` was negotiated on this session.
    pub supports_symmetric_v2: bool,
    /// Relay-attested remote IP observed on the relay control plane (present on relayed sessions).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_peer_observed_ip: Option<String>,
    /// Active gateway port-mapping protocol attached to this session, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port_map_protocol: Option<PortMapProtocol>,
}

/// Serializable snapshot of the local NAT & dual-stack profile discovered during P2P preparation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NatProfileSnapshot {
    pub observed_at_ms: u64,
    pub ipv4_behavior: NatMappingBehavior,
    pub ipv6_available: bool,
    pub port_mapped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port_map_protocol: Option<PortMapProtocol>,
    pub bypassed_tun: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_stun_rtt_ms: Option<u64>,
}

impl NatProfileSnapshot {
    /// Converts a runtime [`NatProfile`] into a JSON-serializable diagnostics snapshot.
    #[must_use]
    pub fn from_profile(profile: &NatProfile, observed_at_ms: u64) -> Self {
        Self {
            observed_at_ms,
            ipv4_behavior: profile.ipv4_behavior,
            ipv6_available: profile.ipv6_available,
            port_mapped: profile.port_mapped,
            port_map_protocol: profile.port_map_protocol,
            bypassed_tun: profile.bypassed_tun,
            primary_stun_rtt_ms: profile
                .primary_stun_rtt
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        }
    }
}

/// Outcome of a single cross-WAN P2P upgrade attempt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum P2pAttemptOutcome {
    Succeeded,
    #[default]
    Failed,
    Rejected,
    Expired,
    Deferred,
}

impl P2pAttemptOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
            Self::Deferred => "deferred",
        }
    }
}

/// Count of successful P2P upgrades broken down by winning traversal strategy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct P2pStrategyCounts {
    pub direct_ipv6: u64,
    pub port_mapped_ipv4: u64,
    pub simultaneous_ipv4: u64,
    pub symmetric_birthday_ipv4: u64,
}

impl P2pStrategyCounts {
    pub fn record(&mut self, strategy: PunchStrategy) {
        match strategy {
            PunchStrategy::DirectIpv6 => {
                self.direct_ipv6 = self.direct_ipv6.saturating_add(1);
            }
            PunchStrategy::PortMappedIpv4 => {
                self.port_mapped_ipv4 = self.port_mapped_ipv4.saturating_add(1);
            }
            PunchStrategy::SimultaneousIpv4 => {
                self.simultaneous_ipv4 = self.simultaneous_ipv4.saturating_add(1);
            }
            PunchStrategy::SymmetricBirthdayIpv4 => {
                self.symmetric_birthday_ipv4 = self.symmetric_birthday_ipv4.saturating_add(1);
            }
        }
    }
}

/// Privacy-safe structured record of one cross-WAN P2P hole-punching / upgrade attempt.
///
/// Privacy invariant: NEVER stores bearer tokens, Phase-1 `punch_token`, or Phase-2 TLS exporter
/// secrets — only NAT classification, candidate counts/origins, protocol flags, timing, and
/// redacted error summaries.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct P2pAttemptRecord {
    pub ts_ms: u64,
    pub peer_id: String,
    /// `"initiator"` or `"responder"`.
    pub role: String,
    pub attempt_id: u64,
    pub outcome: P2pAttemptOutcome,
    pub duration_ms: u64,
    pub local_nat_behavior: NatMappingBehavior,
    pub local_ipv6_available: bool,
    pub local_bypassed_tun: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_port_map_protocol: Option<PortMapProtocol>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_stun_rtt_ms: Option<u64>,
    pub local_v6_candidates: usize,
    pub local_v4_candidates: usize,
    pub remote_v6_candidates: usize,
    pub remote_v4_candidates: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_candidate_origins: Vec<CandidateOrigin>,
    pub peer_supports_symmetric_v2: bool,
    pub has_verified_peer_ipv4: bool,
    pub has_symmetric_v2_secret: bool,
    pub symmetric_v2_eligible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<PunchStrategy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_kind: Option<TransportPathKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub established_rtt_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl P2pAttemptRecord {
    /// Applies pre-punch [`P2pBundleTelemetry`] fields onto this record.
    pub fn apply_bundle_telemetry(&mut self, summary: &P2pBundleTelemetry) {
        self.local_nat_behavior = summary.nat_profile.ipv4_behavior;
        self.local_ipv6_available = summary.nat_profile.ipv6_available;
        self.local_bypassed_tun = summary.nat_profile.bypassed_tun;
        self.local_port_map_protocol = summary.nat_profile.port_map_protocol;
        self.primary_stun_rtt_ms = summary
            .nat_profile
            .primary_stun_rtt
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        self.local_v6_candidates = summary.local_v6_candidates;
        self.local_v4_candidates = summary.local_v4_candidates;
        self.local_candidate_origins
            .clone_from(&summary.local_candidate_origins);
    }

    /// Returns `true` when this attempt captured a real local NAT / dual-stack preparation probe.
    #[must_use]
    pub const fn has_observed_nat_profile(&self) -> bool {
        self.local_v6_candidates > 0
            || self.local_v4_candidates > 0
            || !matches!(self.local_nat_behavior, NatMappingBehavior::Unknown)
            || self.local_ipv6_available
            || self.local_port_map_protocol.is_some()
    }

    /// Extracts a [`NatProfileSnapshot`] from this record when local probe data is present.
    #[must_use]
    pub fn nat_profile_snapshot(&self) -> Option<NatProfileSnapshot> {
        self.has_observed_nat_profile()
            .then_some(NatProfileSnapshot {
                observed_at_ms: self.ts_ms,
                ipv4_behavior: self.local_nat_behavior,
                ipv6_available: self.local_ipv6_available,
                port_mapped: self.local_port_map_protocol.is_some(),
                port_map_protocol: self.local_port_map_protocol,
                bypassed_tun: self.local_bypassed_tun,
                primary_stun_rtt_ms: self.primary_stun_rtt_ms,
            })
    }
}

/// Bounded lifetime cross-WAN P2P upgrade & NAT traversal diagnostics included in
/// [`DiagnosticsSnapshot`] and exported diagnostic bundles.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct P2pDiagnosticsSummary {
    pub total_attempts: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub rejected: u64,
    pub expired: u64,
    pub deferred: u64,
    pub by_strategy: P2pStrategyCounts,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_nat_profile: Option<NatProfileSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_attempts: Vec<P2pAttemptRecord>,
}

impl P2pDiagnosticsSummary {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total_attempts == 0
            && self.latest_nat_profile.is_none()
            && self.recent_attempts.is_empty()
    }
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
    /// Cumulative wire bytes received on this USP stream transport.
    pub rx_bytes: u64,
    /// Cumulative wire bytes transmitted on this USP stream transport.
    pub tx_bytes: u64,
    /// `true` when this stream rode a relayed path (`EncryptedRelay` or relayed QUIC fallback).
    pub relayed: bool,
    /// `true` for local loopback self-test streams (excluded from remote-peer traffic totals).
    pub loopback: bool,
    pub history_1s: Vec<UspSecondSample>,
}

/// Cumulative USP stream wire-byte totals for one peer or across the entire process.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UspTrafficBucket {
    /// Cumulative wire bytes received on USP media transports.
    pub rx_bytes: u64,
    /// Cumulative wire bytes transmitted on USP media transports.
    pub tx_bytes: u64,
    /// Subset of `rx_bytes + tx_bytes` carried over direct paths (LAN UDP / P2P WAN QUIC).
    pub direct_bytes: u64,
    /// Subset of `rx_bytes + tx_bytes` carried over relay paths (`Relay` / relayed QUIC fallback).
    pub relay_bytes: u64,
    /// Total USP stream sessions counted in this bucket.
    pub sessions: u64,
}

impl UspTrafficBucket {
    /// Returns `true` when no bytes and no sessions have been recorded in this bucket.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.rx_bytes == 0
            && self.tx_bytes == 0
            && self.direct_bytes == 0
            && self.relay_bytes == 0
            && self.sessions == 0
    }

    /// Total bidirectional wire bytes (`rx_bytes + tx_bytes`).
    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.rx_bytes.saturating_add(self.tx_bytes)
    }

    /// Percentage (`0.0..=100.0`) of USP media bytes carried over direct paths (`None` if 0 bytes).
    #[must_use]
    pub fn direct_ratio_pct(&self) -> Option<f32> {
        let denom = self.direct_bytes.saturating_add(self.relay_bytes);
        if denom == 0 {
            return None;
        }
        Some(((self.direct_bytes as f64) * 100.0 / (denom as f64)) as f32)
    }

    fn record_delta(&mut self, delta_rx: u64, delta_tx: u64, relayed: bool) {
        self.rx_bytes = self.rx_bytes.saturating_add(delta_rx);
        self.tx_bytes = self.tx_bytes.saturating_add(delta_tx);
        let delta_total = delta_rx.saturating_add(delta_tx);
        if relayed {
            self.relay_bytes = self.relay_bytes.saturating_add(delta_total);
        } else {
            self.direct_bytes = self.direct_bytes.saturating_add(delta_total);
        }
    }

    fn merge_from(&mut self, other: &Self) {
        self.rx_bytes = self.rx_bytes.saturating_add(other.rx_bytes);
        self.tx_bytes = self.tx_bytes.saturating_add(other.tx_bytes);
        self.direct_bytes = self.direct_bytes.saturating_add(other.direct_bytes);
        self.relay_bytes = self.relay_bytes.saturating_add(other.relay_bytes);
        self.sessions = self.sessions.saturating_add(other.sessions);
    }
}

/// Cumulative USP stream traffic attributed to a single remote peer during this process lifetime.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerUspTrafficStats {
    pub peer_id: String,
    #[serde(flatten)]
    pub totals: UspTrafficBucket,
}

/// Lifetime cumulative USP media traffic summary (survives rolling eviction of individual streams).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UspTrafficSummary {
    pub total: UspTrafficBucket,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<PeerUspTrafficStats>,
    /// Explicit bucket for historical inactive peers folded when exceeding `MAX_USP_TRAFFIC_PEERS`.
    #[serde(default, skip_serializing_if = "UspTrafficBucket::is_empty")]
    pub overflow: UspTrafficBucket,
}

/// Combined lifetime traffic snapshot exposed to UI and diagnostics (USP media + QUIC bulk transfers).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeTrafficSnapshot {
    pub usp: UspTrafficSummary,
    pub bulk_bytes_rx: u64,
    pub bulk_bytes_tx: u64,
}

impl RuntimeTrafficSnapshot {
    /// Total lifetime received bytes across USP media and QUIC bulk transfers.
    #[must_use]
    pub const fn total_rx_bytes(&self) -> u64 {
        self.usp.total.rx_bytes.saturating_add(self.bulk_bytes_rx)
    }

    /// Total lifetime transmitted bytes across USP media and QUIC bulk transfers.
    #[must_use]
    pub const fn total_tx_bytes(&self) -> u64 {
        self.usp.total.tx_bytes.saturating_add(self.bulk_bytes_tx)
    }

    /// Total lifetime bidirectional bytes across USP media and QUIC bulk transfers.
    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.total_rx_bytes().saturating_add(self.total_tx_bytes())
    }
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

#[derive(Debug, Clone)]
struct ActiveStreamAccounting {
    peer_id: String,
    rx_bytes: u64,
    tx_bytes: u64,
    relayed: bool,
    loopback: bool,
}

#[derive(Debug, Default)]
struct UspDiagState {
    streams: VecDeque<UspStreamDiagnostics>,
    /// Independent baseline tracker for every active stream so evicting an active stream from the
    /// 8-entry `streams` ring never drops lifetime byte accounting.
    active_accounting: HashMap<(String, u64), ActiveStreamAccounting>,
    total: UspTrafficBucket,
    peers: HashMap<String, UspTrafficBucket>,
    overflow: UspTrafficBucket,
}

impl UspDiagState {
    fn is_peer_active(&self, peer_id: &str) -> bool {
        self.active_accounting
            .values()
            .any(|a| !a.loopback && a.peer_id == peer_id)
    }

    fn prune_inactive_peers(&mut self) {
        while self.peers.len() > MAX_USP_TRAFFIC_PEERS {
            // Evict the smallest inactive historical peer into `overflow` so every active peer
            // retains a dedicated, unsplit bucket even when concurrent active peers exceed
            // `MAX_USP_TRAFFIC_PEERS`.
            let Some(victim_id) = self
                .peers
                .iter()
                .filter(|(id, _)| !self.is_peer_active(id))
                .min_by(|(id_a, a), (id_b, b)| {
                    a.total_bytes()
                        .cmp(&b.total_bytes())
                        .then_with(|| id_a.cmp(id_b))
                })
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            if let Some(evicted) = self.peers.remove(&victim_id) {
                self.overflow.merge_from(&evicted);
            }
        }
    }

    fn record_peer_session(&mut self, peer_id: &str) {
        self.total.sessions = self.total.sessions.saturating_add(1);
        if peer_id.is_empty() {
            return;
        }
        let bucket = self.peers.entry(peer_id.to_owned()).or_default();
        bucket.sessions = bucket.sessions.saturating_add(1);
        self.prune_inactive_peers();
    }

    fn record_delta(&mut self, peer_id: &str, delta_rx: u64, delta_tx: u64, relayed: bool) {
        if delta_rx == 0 && delta_tx == 0 {
            return;
        }
        self.total.record_delta(delta_rx, delta_tx, relayed);
        if peer_id.is_empty() {
            return;
        }
        self.peers
            .entry(peer_id.to_owned())
            .or_default()
            .record_delta(delta_rx, delta_tx, relayed);
        self.prune_inactive_peers();
    }

    fn apply_active_bytes(
        &mut self,
        role: &str,
        session_id: u64,
        rx_bytes: u64,
        tx_bytes: u64,
    ) -> bool {
        let key = (role.to_owned(), session_id);
        let Some((peer_id, delta_rx, delta_tx, relayed, loopback)) =
            self.active_accounting.get_mut(&key).map(|acc| {
                let drx = rx_bytes.saturating_sub(acc.rx_bytes);
                let dtx = tx_bytes.saturating_sub(acc.tx_bytes);
                acc.rx_bytes = acc.rx_bytes.max(rx_bytes);
                acc.tx_bytes = acc.tx_bytes.max(tx_bytes);
                (acc.peer_id.clone(), drx, dtx, acc.relayed, acc.loopback)
            })
        else {
            return false;
        };
        if !loopback {
            self.record_delta(&peer_id, delta_rx, delta_tx, relayed);
        }
        delta_rx > 0 || delta_tx > 0
    }
}

/// Shared registry collecting live/recent USP sender & receiver diagnostics plus always-on trace.
#[derive(Debug)]
pub struct UspDiagnosticsRegistry {
    state: OrderedMutex<UspDiagState>,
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
            state: OrderedMutex::new(
                UspDiagState {
                    streams: VecDeque::with_capacity(MAX_USP_STREAM_DIAG_ENTRIES),
                    active_accounting: HashMap::new(),
                    total: UspTrafficBucket::default(),
                    peers: HashMap::new(),
                    overflow: UspTrafficBucket::default(),
                },
                LockRank::TELEMETRY,
                "UspDiagnosticsRegistry::state",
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
        if entry.transport == "Relay" {
            entry.relayed = true;
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (entry.role.clone(), entry.session_id);
        let prev = guard
            .active_accounting
            .get(&key)
            .map(|a| (a.rx_bytes, a.tx_bytes))
            .or_else(|| {
                guard
                    .streams
                    .iter()
                    .find(|s| s.role == entry.role && s.session_id == entry.session_id)
                    .map(|s| (s.rx_bytes, s.tx_bytes))
            });
        let existed = prev.is_some();
        let (prev_rx, prev_tx) = prev.unwrap_or((0, 0));
        guard
            .streams
            .retain(|s| !(s.role == entry.role && s.session_id == entry.session_id));
        while guard.streams.len() >= MAX_USP_STREAM_DIAG_ENTRIES {
            if let Some(pos) = guard.streams.iter().position(|s| !s.active) {
                guard.streams.remove(pos);
            } else {
                guard.streams.pop_front();
            }
        }
        let next_rx = entry.rx_bytes.max(prev_rx);
        let next_tx = entry.tx_bytes.max(prev_tx);
        entry.rx_bytes = next_rx;
        entry.tx_bytes = next_tx;
        guard.active_accounting.insert(
            key,
            ActiveStreamAccounting {
                peer_id: entry.peer_id.clone(),
                rx_bytes: next_rx,
                tx_bytes: next_tx,
                relayed: entry.relayed,
                loopback: entry.loopback,
            },
        );
        if !entry.loopback {
            if !existed {
                guard.record_peer_session(&entry.peer_id);
            }
            let delta_rx = next_rx.saturating_sub(prev_rx);
            let delta_tx = next_tx.saturating_sub(prev_tx);
            guard.record_delta(&entry.peer_id, delta_rx, delta_tx, entry.relayed);
        }
        guard.streams.push_back(entry);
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
        rx_bytes: u64,
        tx_bytes: u64,
        push_history: bool,
    ) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = guard.apply_active_bytes(role, session_id, rx_bytes, tx_bytes);
        let Some(pos) = guard
            .streams
            .iter()
            .rposition(|s| s.role == role && s.session_id == session_id)
        else {
            return;
        };
        let ts_ms = if sample.ts_ms > 0 {
            sample.ts_ms
        } else {
            now_epoch_ms()
        };
        sample.ts_ms = ts_ms;
        let entry = &mut guard.streams[pos];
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
        entry.rx_bytes = entry.rx_bytes.max(rx_bytes);
        entry.tx_bytes = entry.tx_bytes.max(tx_bytes);
        if push_history {
            if entry.history_1s.len() >= USP_HISTORY_RING_CAPACITY {
                let overflow = entry.history_1s.len() + 1 - USP_HISTORY_RING_CAPACITY;
                entry.history_1s.drain(0..overflow);
            }
            entry.history_1s.push(sample);
        }
    }

    /// Updates cumulative wire bytes for an existing stream without pushing a 1s sample
    /// (typically called right after transport shutdown so short or evicted streams report exact
    /// final totals).
    pub fn update_stream_bytes(&self, role: &str, session_id: u64, rx_bytes: u64, tx_bytes: u64) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = guard.apply_active_bytes(role, session_id, rx_bytes, tx_bytes);
        if let Some(entry) = guard
            .streams
            .iter_mut()
            .rev()
            .find(|s| s.role == role && s.session_id == session_id)
        {
            let entry_changed = rx_bytes > entry.rx_bytes || tx_bytes > entry.tx_bytes;
            entry.rx_bytes = entry.rx_bytes.max(rx_bytes);
            entry.tx_bytes = entry.tx_bytes.max(tx_bytes);
            if changed || entry_changed {
                entry.updated_ts_ms = now_epoch_ms();
            }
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
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard
            .streams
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
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .active_accounting
            .remove(&(role.to_owned(), session_id));
        guard.prune_inactive_peers();
        if let Some(entry) = guard
            .streams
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
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .streams
            .iter()
            .cloned()
            .collect()
    }

    /// Returns lifetime cumulative USP wire-byte totals (overall and per-peer sorted by bytes desc).
    pub fn snapshot_traffic(&self) -> UspTrafficSummary {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut peers: Vec<PeerUspTrafficStats> = guard
            .peers
            .iter()
            .map(|(peer_id, totals)| PeerUspTrafficStats {
                peer_id: peer_id.clone(),
                totals: totals.clone(),
            })
            .collect();
        peers.sort_by(|a, b| {
            b.totals
                .total_bytes()
                .cmp(&a.totals.total_bytes())
                .then_with(|| a.peer_id.cmp(&b.peer_id))
        });
        UspTrafficSummary {
            total: guard.total.clone(),
            peers,
            overflow: guard.overflow.clone(),
        }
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
    #[serde(default)]
    pub usp_traffic: UspTrafficSummary,
    #[serde(default, skip_serializing_if = "P2pDiagnosticsSummary::is_empty")]
    pub p2p: P2pDiagnosticsSummary,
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
            usp_traffic: UspTrafficSummary::default(),
            p2p: P2pDiagnosticsSummary::default(),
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
    pub path_kind: Option<TransportPathKind>,
    pub supports_symmetric_v2: bool,
    pub relay_peer_observed_ip: Option<&'a str>,
    pub port_map_protocol: Option<PortMapProtocol>,
}

/// Fixed-capacity in-process telemetry ring buffer + runtime counters.
#[derive(Debug)]
pub struct FlightRecorder {
    capacity: usize,
    next_seq: u64,
    events: VecDeque<FlightEvent>,
    counters: TelemetryCounters,
    interval_pointer_rx_max_gap_ms: u64,
    bulk_bytes_rx_atomic: Arc<AtomicU64>,
    bulk_bytes_tx_atomic: Arc<AtomicU64>,
    rtt_stats: HashMap<String, RttAccumulator>,
    p2p_summary: P2pDiagnosticsSummary,
    p2p_recent: VecDeque<P2pAttemptRecord>,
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
            bulk_bytes_rx_atomic: Arc::new(AtomicU64::new(0)),
            bulk_bytes_tx_atomic: Arc::new(AtomicU64::new(0)),
            rtt_stats: HashMap::new(),
            p2p_summary: P2pDiagnosticsSummary::default(),
            p2p_recent: VecDeque::with_capacity(MAX_P2P_DIAG_ATTEMPTS),
        }
    }

    /// Records a bounded cross-WAN P2P upgrade attempt into both lifetime P2P diagnostics and the
    /// flight-recorder event ring.
    pub fn record_p2p_attempt(&mut self, mut record: P2pAttemptRecord) {
        if record.ts_ms == 0 {
            record.ts_ms = now_epoch_ms();
        }
        if let Some(ref mut detail) = record.detail {
            truncate_utf8_in_place(detail, 240);
        }
        self.p2p_summary.total_attempts = self.p2p_summary.total_attempts.saturating_add(1);
        match record.outcome {
            P2pAttemptOutcome::Succeeded => {
                self.p2p_summary.succeeded = self.p2p_summary.succeeded.saturating_add(1);
                if let Some(strategy) = record.strategy {
                    self.p2p_summary.by_strategy.record(strategy);
                }
            }
            P2pAttemptOutcome::Failed => {
                self.p2p_summary.failed = self.p2p_summary.failed.saturating_add(1);
            }
            P2pAttemptOutcome::Rejected => {
                self.p2p_summary.rejected = self.p2p_summary.rejected.saturating_add(1);
            }
            P2pAttemptOutcome::Expired => {
                self.p2p_summary.expired = self.p2p_summary.expired.saturating_add(1);
            }
            P2pAttemptOutcome::Deferred => {
                self.p2p_summary.deferred = self.p2p_summary.deferred.saturating_add(1);
            }
        }
        if let Some(nat_snap) = record.nat_profile_snapshot() {
            self.p2p_summary.latest_nat_profile = Some(nat_snap);
        }
        let summary_detail = format!(
            "role={} attempt={} outcome={} nat={} v6={} port_map={} cands=v6:{}/{} v4:{}/{} sym_v2={} strategy={} path={} dur={}ms{}",
            record.role,
            record.attempt_id,
            record.outcome.as_str(),
            record.local_nat_behavior.label_zh(),
            record.local_ipv6_available,
            record
                .local_port_map_protocol
                .map_or("none", PortMapProtocol::label),
            record.local_v6_candidates,
            record.remote_v6_candidates,
            record.local_v4_candidates,
            record.remote_v4_candidates,
            record.symmetric_v2_eligible,
            record.strategy.map_or("-", PunchStrategy::label_zh),
            record.path_kind.map_or("-", TransportPathKind::label_zh),
            record.duration_ms,
            record
                .detail
                .as_deref()
                .map_or_else(String::new, |d| format!(" detail={d}")),
        );
        self.record_event(
            record.ts_ms,
            FlightEventKind::P2pUpgrade,
            (!record.peer_id.is_empty()).then_some(record.peer_id.as_str()),
            summary_detail,
        );
        while self.p2p_recent.len() >= MAX_P2P_DIAG_ATTEMPTS {
            self.p2p_recent.pop_front();
        }
        self.p2p_recent.push_back(record);
    }

    /// Returns a shared atomic counter incremented by spawned async bulk receive tasks (e.g.
    /// staged table downloads that return directly to `TableDrops`).
    pub fn bulk_bytes_rx_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.bulk_bytes_rx_atomic)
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

    /// Returns cumulative `(bulk_bytes_rx, bulk_bytes_tx)` including lock-free atomic updates.
    #[must_use]
    pub fn bulk_bytes(&self) -> (u64, u64) {
        (
            self.counters
                .bulk_bytes_rx
                .saturating_add(self.bulk_bytes_rx_atomic.load(Ordering::Relaxed)),
            self.counters
                .bulk_bytes_tx
                .saturating_add(self.bulk_bytes_tx_atomic.load(Ordering::Relaxed)),
        )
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

    /// Records completed incoming bulk / inline payload bytes.
    pub fn record_bulk_rx(&mut self, ts_ms: u64, peer_id: &str, bytes: u64, kind: &str) {
        self.counters.bulk_bytes_rx = self.counters.bulk_bytes_rx.saturating_add(bytes);
        self.record_event(
            ts_ms,
            FlightEventKind::BulkCompleted,
            Some(peer_id),
            format!("rx {kind} ({bytes} B)"),
        );
    }

    /// Records completed outgoing bulk / inline payload bytes symmetrically with [`Self::record_bulk_rx`].
    pub fn record_bulk_tx(&mut self, ts_ms: u64, peer_id: &str, bytes: u64, kind: &str) {
        self.counters.bulk_bytes_tx = self.counters.bulk_bytes_tx.saturating_add(bytes);
        self.record_event(
            ts_ms,
            FlightEventKind::BulkCompleted,
            Some(peer_id),
            format!("tx {kind} ({bytes} B)"),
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
        counters.bulk_bytes_rx = counters
            .bulk_bytes_rx
            .saturating_add(self.bulk_bytes_rx_atomic.load(Ordering::Relaxed));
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
                        path_kind: p.path_kind,
                        supports_symmetric_v2: p.supports_symmetric_v2,
                        relay_peer_observed_ip: p.relay_peer_observed_ip.map(ToOwned::to_owned),
                        port_map_protocol: p.port_map_protocol,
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
                        path_kind: p.path_kind,
                        supports_symmetric_v2: p.supports_symmetric_v2,
                        relay_peer_observed_ip: p.relay_peer_observed_ip.map(ToOwned::to_owned),
                        port_map_protocol: p.port_map_protocol,
                    }
                }
            })
            .collect();
        peer_rtt.sort_by(|a, b| a.peer_id.cmp(&b.peer_id));

        let mut p2p = self.p2p_summary.clone();
        p2p.recent_attempts = self.p2p_recent.iter().cloned().collect();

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
            usp_traffic: UspTrafficSummary::default(),
            p2p,
            trace_status: TraceStatus::default(),
            trace_anomalies: Vec::new(),
            recent_events: self.events.iter().cloned().collect(),
        }
    }
}

fn truncate_utf8_in_place(s: &mut String, max_chars: usize) {
    if s.chars().count() <= max_chars {
        return;
    }
    if let Some((byte_idx, _)) = s.char_indices().nth(max_chars) {
        s.truncate(byte_idx);
        s.push('…');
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
                path_kind: Some(TransportPathKind::DirectLan),
                supports_symmetric_v2: true,
                relay_peer_observed_ip: None,
                port_map_protocol: None,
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
                (sec + 1) * 562_500,
                (sec + 1) * 1_024,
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
            80 * 562_500 + 10_000,
            80 * 1_024 + 512,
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

    #[test]
    fn usp_traffic_summary_accumulates_across_evictions_and_splits_direct_vs_relay() {
        let reg = UspDiagnosticsRegistry::new();

        // Register 12 distinct streams (> MAX_USP_STREAM_DIAG_ENTRIES = 8):
        // - 8 direct WAN QUIC sessions with `qianding` (1_000_000 rx + 20_000 tx each)
        // - 2 direct LAN UDP sessions with `superbia` (500_000 rx + 10_000 tx each)
        // - 1 Relay session with `studio-relay` (2_000_000 rx + 50_000 tx)
        // - 1 relayed QUIC fallback session (`relayed = true`, `transport = "QUIC"`) with `studio-relay`
        //   (1_000_000 rx + 30_000 tx)
        for sid in 1..=8u64 {
            reg.register_stream(UspStreamDiagnostics {
                role: "receiver".to_owned(),
                peer_id: "qianding".to_owned(),
                session_id: sid,
                transport: "QUIC".to_owned(),
                relayed: false,
                ..UspStreamDiagnostics::default()
            });
            reg.update_stream_sample(
                "receiver",
                sid,
                UspSecondSample {
                    bitrate_kbps: 4_000,
                    ..UspSecondSample::default()
                },
                30,
                0,
                1,
                600_000,
                10_000,
                true,
            );
            // Stale lower counter must never subtract or double-count.
            reg.update_stream_bytes("receiver", sid, 400_000, 5_000);
            reg.update_stream_bytes("receiver", sid, 1_000_000, 20_000);
            reg.mark_stream_stopped("receiver", sid, None);
        }

        for sid in 9..=10u64 {
            reg.register_stream(UspStreamDiagnostics {
                role: "receiver".to_owned(),
                peer_id: "superbia".to_owned(),
                session_id: sid,
                transport: "UDP".to_owned(),
                ..UspStreamDiagnostics::default()
            });
            reg.update_stream_bytes("receiver", sid, 500_000, 10_000);
            reg.mark_stream_stopped("receiver", sid, None);
        }

        reg.register_stream(UspStreamDiagnostics {
            role: "receiver".to_owned(),
            peer_id: "studio-relay".to_owned(),
            session_id: 11,
            transport: "Relay".to_owned(),
            ..UspStreamDiagnostics::default()
        });
        reg.update_stream_bytes("receiver", 11, 2_000_000, 50_000);
        reg.mark_stream_stopped("receiver", 11, None);

        reg.register_stream(UspStreamDiagnostics {
            role: "receiver".to_owned(),
            peer_id: "studio-relay".to_owned(),
            session_id: 12,
            transport: "QUIC".to_owned(),
            relayed: true,
            ..UspStreamDiagnostics::default()
        });
        reg.update_stream_bytes("receiver", 12, 1_000_000, 30_000);

        // Stream ring stays bounded while lifetime traffic summary retains all 12 sessions.
        assert_eq!(reg.snapshot_streams().len(), MAX_USP_STREAM_DIAG_ENTRIES);
        let summary = reg.snapshot_traffic();
        let expected_direct = 8 * (1_000_000 + 20_000) + 2 * (500_000 + 10_000);
        let expected_relay = (2_000_000 + 50_000) + (1_000_000 + 30_000);
        assert_eq!(summary.total.sessions, 12);
        assert_eq!(summary.total.rx_bytes, 8 * 1_000_000 + 2 * 500_000 + 3_000_000);
        assert_eq!(summary.total.tx_bytes, 8 * 20_000 + 2 * 10_000 + 80_000);
        assert_eq!(summary.total.direct_bytes, expected_direct);
        assert_eq!(summary.total.relay_bytes, expected_relay);
        assert_eq!(summary.total.total_bytes(), expected_direct + expected_relay);
        let ratio = summary.total.direct_ratio_pct().expect("non-zero ratio");
        assert!((ratio - 74.88).abs() < 0.2, "unexpected direct ratio: {ratio}");

        // Peers are sorted by total_bytes descending: qianding > studio-relay > superbia.
        let ids: Vec<&str> = summary.peers.iter().map(|p| p.peer_id.as_str()).collect();
        assert_eq!(ids, vec!["qianding", "studio-relay", "superbia"]);
        assert_eq!(summary.peers[1].totals.relay_bytes, expected_relay);
        assert_eq!(summary.peers[1].totals.direct_bytes, 0);

        // Legacy DiagnosticsSnapshot JSON without `usp_traffic` or stream `rx_bytes`/`tx_bytes`/`relayed`
        // still deserializes cleanly via `#[serde(default)]`.
        let legacy_json = r#"{"local_device_id":"old-host","os":"macos","app_version":"0.3.10","usp_streams":[{"role":"receiver","peer_id":"win","session_id":1,"active":false,"transport":"UDP"}]}"#;
        let decoded: DiagnosticsSnapshot =
            serde_json::from_str(legacy_json).expect("legacy DiagnosticsSnapshot must decode");
        assert_eq!(decoded.usp_traffic, UspTrafficSummary::default());
        assert_eq!(decoded.usp_streams[0].rx_bytes, 0);
        assert_eq!(decoded.usp_streams[0].tx_bytes, 0);
        assert!(!decoded.usp_streams[0].relayed);
        assert!(!decoded.usp_streams[0].loopback);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn usp_traffic_tracks_evicted_active_streams_excludes_loopback_and_conserves_overflow() {
        let reg = UspDiagnosticsRegistry::new();

        // 1. Register 9 CONCURRENT active streams (exceeding the 8-entry diagnostics ring).
        // Stream 1 is evicted from `streams` when stream 9 registers, yet subsequent samples and
        // final byte updates for stream 1 MUST still be accounted in lifetime & per-peer totals.
        for sid in 1..=9u64 {
            reg.register_stream(UspStreamDiagnostics {
                role: "receiver".to_owned(),
                peer_id: format!("peer-{sid}"),
                session_id: sid,
                transport: "UDP".to_owned(),
                ..UspStreamDiagnostics::default()
            });
            reg.update_stream_bytes("receiver", sid, 100_000, 1_000);
        }
        assert_eq!(reg.snapshot_streams().len(), MAX_USP_STREAM_DIAG_ENTRIES);
        assert!(
            !reg.snapshot_streams().iter().any(|s| s.session_id == 1),
            "stream 1 must have been evicted from the bounded 8-entry diagnostics ring"
        );

        // Stream 1 continues generating samples and final shutdown bytes after eviction.
        reg.update_stream_sample(
            "receiver",
            1,
            UspSecondSample {
                bitrate_kbps: 2_400,
                ..UspSecondSample::default()
            },
            15,
            0,
            1,
            400_000,
            4_000,
            true,
        );
        reg.update_stream_bytes("receiver", 1, 550_000, 5_500);
        reg.mark_stream_stopped("receiver", 1, None);

        // 2. Local loopback self-test traffic MUST NOT pollute remote totals, peer list, or direct ratio.
        reg.register_stream(UspStreamDiagnostics {
            role: "receiver".to_owned(),
            peer_id: "local-loopback".to_owned(),
            session_id: 999,
            transport: "UDP".to_owned(),
            loopback: true,
            ..UspStreamDiagnostics::default()
        });
        reg.update_stream_bytes("receiver", 999, 99_000_000, 1_000_000);
        reg.mark_stream_stopped("receiver", 999, None);

        let snap = reg.snapshot_traffic();
        assert_eq!(snap.total.sessions, 9);
        assert_eq!(snap.total.rx_bytes, 550_000 + 8 * 100_000);
        assert_eq!(snap.total.tx_bytes, 5_500 + 8 * 1_000);
        assert!(
            !snap.peers.iter().any(|p| p.peer_id == "local-loopback"),
            "loopback stream must never appear in remote peer traffic summary"
        );
        let peer1 = snap
            .peers
            .iter()
            .find(|p| p.peer_id == "peer-1")
            .expect("evicted active peer-1 must preserve full cumulative bytes");
        assert_eq!(peer1.totals.rx_bytes, 550_000);
        assert_eq!(peer1.totals.tx_bytes, 5_500);

        for sid in 2..=9u64 {
            reg.mark_stream_stopped("receiver", sid, None);
        }

        // 3. Exceed MAX_USP_TRAFFIC_PEERS: active peers always keep individual buckets while the
        // smallest inactive historical peers fold cleanly into `overflow` with exact conservation.
        let overflow_reg = UspDiagnosticsRegistry::new();
        for idx in 1..=(MAX_USP_TRAFFIC_PEERS as u64) {
            overflow_reg.register_stream(UspStreamDiagnostics {
                role: "receiver".to_owned(),
                peer_id: format!("hist-{idx:04}"),
                session_id: idx,
                transport: "UDP".to_owned(),
                ..UspStreamDiagnostics::default()
            });
            overflow_reg.update_stream_bytes("receiver", idx, idx * 1_000, 100);
            overflow_reg.mark_stream_stopped("receiver", idx, None);
        }
        // Now register 3 brand-new active peers past the cap.
        for extra in 1..=3u64 {
            let sid = 10_000 + extra;
            overflow_reg.register_stream(UspStreamDiagnostics {
                role: "receiver".to_owned(),
                peer_id: format!("active-new-{extra}"),
                session_id: sid,
                transport: "Relay".to_owned(),
                ..UspStreamDiagnostics::default()
            });
            overflow_reg.update_stream_bytes("receiver", sid, 500, 50);
        }
        let ov = overflow_reg.snapshot_traffic();
        assert_eq!(ov.peers.len(), MAX_USP_TRAFFIC_PEERS);
        for extra in 1..=3u64 {
            let id = format!("active-new-{extra}");
            assert!(
                ov.peers.iter().any(|p| p.peer_id == id),
                "active peer {id} must not lose its dedicated bucket on cap overflow"
            );
        }
        assert_eq!(ov.overflow.sessions, 3);
        let peer_rx_sum: u64 = ov.peers.iter().map(|p| p.totals.rx_bytes).sum();
        let peer_tx_sum: u64 = ov.peers.iter().map(|p| p.totals.tx_bytes).sum();
        assert_eq!(ov.total.rx_bytes, peer_rx_sum + ov.overflow.rx_bytes);
        assert_eq!(ov.total.tx_bytes, peer_tx_sum + ov.overflow.tx_bytes);

        // 4. Full concurrency past MAX_USP_TRAFFIC_PEERS (257 simultaneously active peers):
        // peer 257 must keep a complete dedicated bucket (sessions == 1, no split into overflow),
        // and when peer 1 stops, peer 1 folds atomically into `overflow` while peer 257 retains
        // both its earlier and subsequent bytes.
        let conc_reg = UspDiagnosticsRegistry::new();
        let total_conc = (MAX_USP_TRAFFIC_PEERS as u64) + 1;
        for idx in 1..=total_conc {
            conc_reg.register_stream(UspStreamDiagnostics {
                role: "receiver".to_owned(),
                peer_id: format!("conc-{idx:04}"),
                session_id: idx,
                transport: "UDP".to_owned(),
                ..UspStreamDiagnostics::default()
            });
            conc_reg.update_stream_bytes("receiver", idx, idx * 1_000, idx * 10);
        }
        let all_active = conc_reg.snapshot_traffic();
        assert_eq!(all_active.peers.len(), total_conc as usize);
        assert!(
            all_active.overflow.is_empty(),
            "active peers must never be split into overflow while live"
        );
        let last_id = format!("conc-{total_conc:04}");
        let last_live = all_active
            .peers
            .iter()
            .find(|p| p.peer_id == last_id)
            .expect("257th active peer must have a dedicated bucket");
        assert_eq!(last_live.totals.sessions, 1);
        assert_eq!(last_live.totals.rx_bytes, total_conc * 1_000);

        // Stop peer 1, then send more traffic on peer 257.
        conc_reg.mark_stream_stopped("receiver", 1, None);
        conc_reg.update_stream_bytes(
            "receiver",
            total_conc,
            total_conc * 1_000 + 50_000,
            total_conc * 10 + 500,
        );
        let after_stop = conc_reg.snapshot_traffic();
        assert_eq!(after_stop.peers.len(), MAX_USP_TRAFFIC_PEERS);
        assert_eq!(after_stop.overflow.sessions, 1);
        assert_eq!(after_stop.overflow.rx_bytes, 1_000);
        assert_eq!(after_stop.overflow.tx_bytes, 10);
        let last_after = after_stop
            .peers
            .iter()
            .find(|p| p.peer_id == last_id)
            .expect("257th active peer must stay intact after peer 1 stops");
        assert_eq!(last_after.totals.sessions, 1);
        assert_eq!(last_after.totals.rx_bytes, total_conc * 1_000 + 50_000);
        assert_eq!(last_after.totals.tx_bytes, total_conc * 10 + 500);
        let conc_sessions: u64 = after_stop.peers.iter().map(|p| p.totals.sessions).sum();
        let conc_rx: u64 = after_stop.peers.iter().map(|p| p.totals.rx_bytes).sum();
        let conc_tx: u64 = after_stop.peers.iter().map(|p| p.totals.tx_bytes).sum();
        assert_eq!(
            after_stop.total.sessions,
            conc_sessions + after_stop.overflow.sessions
        );
        assert_eq!(
            after_stop.total.rx_bytes,
            conc_rx + after_stop.overflow.rx_bytes
        );
        assert_eq!(
            after_stop.total.tx_bytes,
            conc_tx + after_stop.overflow.tx_bytes
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn flight_recorder_p2p_diagnostics_bounds_ring_preserves_nat_profile_and_roundtrips() {
        let mut rec = FlightRecorder::with_default_capacity();
        // Record 30 attempts (> MAX_P2P_DIAG_ATTEMPTS = 24) covering every outcome & strategy.
        for i in 1..=30u64 {
            let (outcome, strategy, path_kind, nat_behavior, port_map, ipv6) = match i % 5 {
                0 => (
                    P2pAttemptOutcome::Succeeded,
                    Some(PunchStrategy::DirectIpv6),
                    Some(TransportPathKind::DirectWanIpv6),
                    NatMappingBehavior::EndpointIndependent,
                    Some(PortMapProtocol::UpnpIgd),
                    true,
                ),
                1 => (
                    P2pAttemptOutcome::Succeeded,
                    Some(PunchStrategy::SymmetricBirthdayIpv4),
                    Some(TransportPathKind::DirectWanIpv4),
                    NatMappingBehavior::SequentialSymmetric { stride: 2 },
                    None,
                    false,
                ),
                2 => (
                    P2pAttemptOutcome::Failed,
                    None,
                    None,
                    NatMappingBehavior::RandomSymmetric,
                    None,
                    false,
                ),
                3 => (
                    P2pAttemptOutcome::Rejected,
                    None,
                    None,
                    NatMappingBehavior::Unknown,
                    None,
                    false,
                ),
                _ => (
                    P2pAttemptOutcome::Expired,
                    None,
                    None,
                    NatMappingBehavior::Unknown,
                    None,
                    false,
                ),
            };
            rec.record_p2p_attempt(P2pAttemptRecord {
                ts_ms: 1_700_000_000_000 + i * 1_000,
                peer_id: format!("peer-{i}"),
                role: if i % 2 == 0 {
                    "initiator".to_owned()
                } else {
                    "responder".to_owned()
                },
                attempt_id: i,
                outcome,
                duration_ms: 150 + i,
                local_nat_behavior: nat_behavior,
                local_ipv6_available: ipv6,
                local_port_map_protocol: port_map,
                local_v6_candidates: usize::from(ipv6),
                local_v4_candidates: usize::from(nat_behavior != NatMappingBehavior::Unknown),
                strategy,
                path_kind,
                detail: (outcome != P2pAttemptOutcome::Succeeded)
                    .then(|| "x".repeat(300)),
                ..P2pAttemptRecord::default()
            });
        }
        // An early rejection with no observed NAT probe must NOT erase latest_nat_profile.
        rec.record_p2p_attempt(P2pAttemptRecord {
            ts_ms: 1_700_000_050_000,
            peer_id: "peer-busy".to_owned(),
            role: "initiator".to_owned(),
            attempt_id: 99,
            outcome: P2pAttemptOutcome::Deferred,
            detail: Some("peer busy".to_owned()),
            ..P2pAttemptRecord::default()
        });

        let snap = rec.snapshot("mac-local", 999, &[]);
        assert_eq!(snap.p2p.total_attempts, 31);
        assert_eq!(snap.p2p.succeeded, 12);
        assert_eq!(snap.p2p.failed, 6);
        assert_eq!(snap.p2p.rejected, 6);
        assert_eq!(snap.p2p.expired, 6);
        assert_eq!(snap.p2p.deferred, 1);
        assert_eq!(snap.p2p.by_strategy.direct_ipv6, 6);
        assert_eq!(snap.p2p.by_strategy.symmetric_birthday_ipv4, 6);
        assert_eq!(snap.p2p.recent_attempts.len(), MAX_P2P_DIAG_ATTEMPTS);
        assert_eq!(snap.p2p.recent_attempts.last().unwrap().attempt_id, 99);
        let nat = snap
            .p2p
            .latest_nat_profile
            .as_ref()
            .expect("latest_nat_profile must be preserved across empty deferred record");
        assert!(nat.ipv6_available);
        assert_eq!(nat.port_map_protocol, Some(PortMapProtocol::UpnpIgd));
        assert!(
            snap.p2p
                .recent_attempts
                .iter()
                .filter_map(|a| a.detail.as_deref())
                .all(|d| d.chars().count() <= 241),
            "overlong failure details must be bounded"
        );
        assert!(
            snap.recent_events
                .iter()
                .any(|e| e.kind == FlightEventKind::P2pUpgrade),
            "flight events must include P2pUpgrade breadcrumbs"
        );

        let raw = serde_json::to_string(&snap).expect("serialize snapshot");
        let parsed: DiagnosticsSnapshot =
            serde_json::from_str(&raw).expect("deserialize snapshot");
        assert_eq!(parsed.p2p, snap.p2p);

        // Verify backward compatibility with legacy DiagnosticsSnapshot JSON lacking `p2p` / `path_kind`.
        let legacy_json = r#"{"local_device_id":"old-mac","os":"macos","app_version":"0.3.13","uptime_ms":1,"connected_peers":1,"ring_capacity":256,"total_events_recorded":0,"counters":{},"capture":{},"injector":{},"windows_elevated":{},"log_file_path":null,"peer_rtt":[{"peer_id":"win","remote_addr":"192.168.1.5:54466","is_outbound":true,"rtt_ms":2.0,"min_rtt_ms":1.0,"max_rtt_ms":3.0,"samples":4}],"usp_streams":[],"trace_status":{},"recent_events":[]}"#;
        let legacy: DiagnosticsSnapshot =
            serde_json::from_str(legacy_json).expect("deserialize legacy snapshot");
        assert!(legacy.p2p.is_empty());
        assert_eq!(legacy.peer_rtt[0].path_kind, None);
    }
}
