//! Privacy-safe Unbezel-only diagnostic log and telemetry wire types.
//!
//! Strictly limited to Unbezel's own operational logs and runtime counters (RTT, datagram rates,
//! hook/inject latencies, UIPI counters) — never arbitrary OS files, keystrokes, or clipboard data.

use serde::{Deserialize, Serialize};

use crate::ops::DenialReason;

/// Single structured log line produced exclusively by Unbezel itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnbezelLogEntry {
    /// Unix epoch timestamp in milliseconds.
    pub ts_ms: u64,
    /// Severity label (`"info"`, `"ok"`, `"warn"`, `"error"`, `"perf"`).
    pub level: String,
    /// Originating Unbezel subsystem (`"app"`, `"hub"`, `"perf"`, `"platform"`, `"updater"`).
    pub subsystem: String,
    /// Human-readable diagnostic message (never contains keystrokes, passwords, or clipboard text).
    pub message: String,
}

/// Wire reply for [`crate::ControlMessage::DiagnosticsRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDiagnosticsResponse {
    pub request_id: u64,
    pub ok: bool,
    pub denial_reason: Option<DenialReason>,
    pub error: Option<String>,
    /// JSON-serialized `DiagnosticsSnapshot` from the target peer.
    pub diagnostics_json: Option<String>,
    /// Bounded slice of the target peer's recent Unbezel-only log entries.
    pub logs: Vec<UnbezelLogEntry>,
}
