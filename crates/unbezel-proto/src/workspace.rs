//! Unified Workspace (P1–P3) protocol payloads:
//! - Remote display wake request/acknowledgement ([`WakeDisplay`] / [`WakeDisplayResult`]).
//! - Adaptive display resolution/DPI negotiation ([`DisplayProfileRequest`] / [`DisplayProfileAck`]).
//! - Controlled-side privacy curtain and lock-on-disconnect ([`PrivacyCurtainConfig`] / [`PrivacyCurtainState`]).
//! - Proportional edge portal slots ([`EdgePortalSlot`] / [`PortalLayoutSync`]).
//!
//! Every struct carries `#[serde(default)]` for forward/backward compatibility in JSON/config
//! files, while wire variants in [`crate::ControlMessage`] are strictly append-only and gated
//! by capability probes so legacy peers never decode unknown discriminants.

use serde::{Deserialize, Serialize};

use crate::{device::DeviceId, focus::Edge};

/// Controller-to-peer request asking a sleeping remote peer to wake its display so the
/// controller can stream and unlock its lock screen without physical access.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WakeDisplay {
    /// Caller-assigned correlation identifier echoed in [`WakeDisplayResult`].
    pub request_id: u64,
    /// Optional trigger context for audit/telemetry (e.g. `"slide_in"`, `"explicit_focus"`).
    pub reason: Option<String>,
}

/// Peer acknowledgement returned after attempting to wake its display in response to
/// [`WakeDisplay`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WakeDisplayResult {
    /// Echoed correlation identifier from [`WakeDisplay`].
    pub request_id: u64,
    /// `true` when the display woke successfully (or was already awake).
    pub awake: bool,
    /// `true` when the remote OS session is currently locked (viewer should expect lock screen).
    pub screen_locked: bool,
    /// Optional failure or diagnostic detail when `awake == false`.
    pub error: Option<String>,
}

/// Request to temporarily adapt a remote display's resolution/DPI scale to match the viewer,
/// or restore the display's original native mode (`restore: true`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplayProfileRequest {
    /// Caller-assigned correlation identifier echoed in [`DisplayProfileAck`].
    pub request_id: u64,
    /// Zero-based display index on multi-monitor peers (`0` = primary/default).
    pub display_index: u32,
    /// Desired width in pixels (ignored when `restore == true`).
    pub width: u32,
    /// Desired height in pixels (ignored when `restore == true`).
    pub height: u32,
    /// Desired DPI scale factor (e.g. `1.0`, `1.5`, `2.0`; ignored when `restore == true`).
    pub scale_factor: f32,
    /// When `true`, restore the peer's previously saved native display mode.
    pub restore: bool,
}

impl Default for DisplayProfileRequest {
    fn default() -> Self {
        Self {
            request_id: 0,
            display_index: 0,
            width: 0,
            height: 0,
            scale_factor: 1.0,
            restore: false,
        }
    }
}

impl DisplayProfileRequest {
    /// Creates a request to adapt `display_index` to `(width, height, scale_factor)`.
    pub const fn adapt(
        request_id: u64,
        display_index: u32,
        width: u32,
        height: u32,
        scale_factor: f32,
    ) -> Self {
        Self {
            request_id,
            display_index,
            width,
            height,
            scale_factor,
            restore: false,
        }
    }

    /// Creates a request to restore `display_index` to its saved native mode.
    pub const fn restore(request_id: u64, display_index: u32) -> Self {
        Self {
            request_id,
            display_index,
            width: 0,
            height: 0,
            scale_factor: 1.0,
            restore: true,
        }
    }

    /// Returns whether this request has valid parameters for negotiation.
    pub fn is_valid(&self) -> bool {
        if self.restore {
            return true;
        }
        self.width > 0
            && self.height > 0
            && self.scale_factor.is_finite()
            && self.scale_factor > 0.0
    }
}

/// Acknowledgement returned by a controlled peer after applying or restoring a
/// [`DisplayProfileRequest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplayProfileAck {
    /// Echoed correlation identifier from [`DisplayProfileRequest`].
    pub request_id: u64,
    /// Zero-based display index acted upon.
    pub display_index: u32,
    /// `true` if the requested adaptation or restoration succeeded.
    pub applied: bool,
    /// `true` if this acknowledgement reflects restoring the original native mode.
    pub restored: bool,
    /// Effective display width in pixels after handling the request.
    pub actual_width: u32,
    /// Effective display height in pixels after handling the request.
    pub actual_height: u32,
    /// Effective display scale factor after handling the request.
    pub actual_scale_factor: f32,
    /// Failure or fallback reason when `applied == false`.
    pub error: Option<String>,
}

impl Default for DisplayProfileAck {
    fn default() -> Self {
        Self {
            request_id: 0,
            display_index: 0,
            applied: false,
            restored: false,
            actual_width: 0,
            actual_height: 0,
            actual_scale_factor: 1.0,
            error: None,
        }
    }
}

/// Controller-to-peer configuration requesting a controlled-side display privacy curtain
/// and/or automatic OS screen lock when the remote session ends or disconnects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrivacyCurtainConfig {
    /// When `true`, obscure/dim the controlled physical monitor while preserving capture.
    pub mask_display: bool,
    /// When `true`, automatically lock the controlled machine's OS session on disconnect.
    pub lock_on_disconnect: bool,
}

/// Controlled-side status report describing the active privacy curtain state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrivacyCurtainState {
    /// Whether the physical display privacy mask is currently active.
    pub curtain_active: bool,
    /// Whether automatic OS lock-on-disconnect is currently armed.
    pub lock_on_disconnect_armed: bool,
    /// `true` if the local physical user dismissed the curtain (e.g. emergency `Esc×3`).
    pub locally_dismissed: bool,
    /// `true` if the controlled host supports display privacy curtain masking.
    pub supported: bool,
    /// Optional diagnostic/error detail.
    pub error: Option<String>,
}

/// Proportional sub-segment `[start_ratio, end_ratio]` (`0.0..=1.0`, `start < end`) along one
/// of a host display's four edges, allowing multiple `SlideScreen` peers to share a single edge
/// cleanly without physical millimeter overlap conflicts.
///
/// - For [`Edge::Left`] / [`Edge::Right`], ratios run top (`0.0`) to bottom (`1.0`).
/// - For [`Edge::Top`] / [`Edge::Bottom`], ratios run left (`0.0`) to right (`1.0`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EdgePortalSlot {
    pub edge: Edge,
    pub start_ratio: f32,
    pub end_ratio: f32,
}

impl Default for EdgePortalSlot {
    fn default() -> Self {
        Self::full(Edge::Right)
    }
}

impl EdgePortalSlot {
    /// Full-edge portal slot (`[0.0, 1.0]`) along `edge`.
    pub const fn full(edge: Edge) -> Self {
        Self {
            edge,
            start_ratio: 0.0,
            end_ratio: 1.0,
        }
    }

    /// Constructs a clamped, validated proportional portal slot (`0.0 <= start < end <= 1.0`).
    ///
    /// Returns `None` if either bound is non-finite or the clamped range is empty (`end <= start`).
    pub fn new(edge: Edge, start_ratio: f32, end_ratio: f32) -> Option<Self> {
        if !start_ratio.is_finite() || !end_ratio.is_finite() {
            return None;
        }
        let start = start_ratio.clamp(0.0, 1.0);
        let end = end_ratio.clamp(0.0, 1.0);
        if end <= start {
            return None;
        }
        Some(Self {
            edge,
            start_ratio: start,
            end_ratio: end,
        })
    }

    /// Returns `true` if both bounds are finite and satisfy `0.0 <= start_ratio < end_ratio <= 1.0`.
    pub fn is_valid(&self) -> bool {
        self.start_ratio.is_finite()
            && self.end_ratio.is_finite()
            && self.start_ratio >= 0.0
            && self.end_ratio <= 1.0
            && self.end_ratio > self.start_ratio
    }

    /// Clamps bounds into `0.0..=1.0`, returning `None` if non-finite or empty.
    pub fn normalized(self) -> Option<Self> {
        Self::new(self.edge, self.start_ratio, self.end_ratio)
    }

    /// Width of the proportional segment (`end_ratio - start_ratio`).
    pub fn span(&self) -> f32 {
        (self.end_ratio - self.start_ratio).max(0.0)
    }

    /// Midpoint of the proportional segment.
    pub fn midpoint(&self) -> f32 {
        f32::midpoint(self.start_ratio, self.end_ratio)
    }

    /// Returns `true` when `ratio` falls inside `[start_ratio, end_ratio]` (inclusive).
    pub fn contains_ratio(&self, ratio: f32) -> bool {
        ratio.is_finite() && ratio >= self.start_ratio && ratio <= self.end_ratio
    }

    /// Half-open membership `[start_ratio, end_ratio)` (with closed upper bound when
    /// `end_ratio >= 1.0`), ensuring adjacent slots like `[0.0, 0.5]` and `[0.5, 1.0]`
    /// partition `[0.0, 1.0]` unambiguously at `0.5`.
    pub fn contains_ratio_partition(&self, ratio: f32) -> bool {
        if !ratio.is_finite() || ratio < self.start_ratio {
            return false;
        }
        if self.end_ratio >= 1.0 - f32::EPSILON {
            ratio <= self.end_ratio
        } else {
            ratio < self.end_ratio
        }
    }

    /// Returns `true` if two slots on the same edge have a strictly positive overlapping interior.
    /// Shared boundaries (e.g. `[0.0, 0.5]` and `[0.5, 1.0]`) are NOT considered overlapping.
    pub fn overlaps(&self, other: &Self) -> bool {
        self.edge == other.edge
            && self.start_ratio < other.end_ratio
            && other.start_ratio < self.end_ratio
    }

    /// Partitions `edge` evenly into `count` contiguous non-overlapping slots.
    pub fn split_even(edge: Edge, count: usize) -> Vec<Self> {
        if count == 0 {
            return Vec::new();
        }
        let denom = count as f32;
        (0..count)
            .map(|i| Self {
                edge,
                start_ratio: (i as f32) / denom,
                end_ratio: if i + 1 == count {
                    1.0
                } else {
                    ((i + 1) as f32) / denom
                },
            })
            .collect()
    }
}

/// Synchronized proportional edge portal slot bindings exchanged across a user's `Personal`
/// devices (gated by capability probe so legacy peers never decode this variant).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PortalLayoutSync {
    pub updated_at_ms: u64,
    /// `(host_device, target_device, slot)` bindings relative to `host_device`'s four edges.
    pub slots: Vec<(DeviceId, DeviceId, EdgePortalSlot)>,
}
