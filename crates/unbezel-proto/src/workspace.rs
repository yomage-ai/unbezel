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

use crate::{
    MonitorRect,
    device::{DeviceId, DisplaySpec},
    focus::Edge,
};

/// Maximum UTF-8 byte length accepted in a single [`crate::ControlMessage::InputText`] frame.
pub const MAX_INPUT_TEXT_BYTES: usize = 4 * 1024;

/// Maximum number of displays carried in [`crate::TLV_TAG_DISPLAY_METADATA`].
pub const MAX_REMOTE_DISPLAYS: usize = 16;

/// Maximum number of LAN MAC addresses advertised in [`crate::TLV_TAG_WOL_MAC_ADDRS`].
pub const MAX_WOL_MAC_ADDRS: usize = 8;

/// Structured error code emitted via [`crate::ControlMessage::InputFeedback`] when an injected
/// input action cannot be executed on the controlled host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteInputErrorCode {
    #[default]
    Unspecified,
    /// Windows `SendSAS` (`Ctrl+Alt+Del`) requires the elevated Unbezel helper or administrator rights.
    SasElevationRequired,
    /// The controlled host denied the input request due to policy or OS accessibility permissions.
    PermissionDenied,
    /// The sender no longer holds the active control lease on the controlled host.
    ControlLeaseLost,
}

/// Complete per-display geometry and label metadata for multi-monitor remote viewing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteDisplayInfo {
    /// Zero-based display index matching `StreamOffer::stream_id` and `DisplayProfileRequest::display_index`.
    pub index: u32,
    /// Human-friendly display name (bounded to 64 bytes).
    pub name: String,
    /// Physical or logical pixel width.
    pub width: u32,
    /// Physical or logical pixel height.
    pub height: u32,
    /// Virtual-desktop X origin.
    pub x: i32,
    /// Virtual-desktop Y origin.
    pub y: i32,
    /// Whether this monitor is the primary OS display.
    pub is_primary: bool,
    /// Display DPI scale factor (e.g. `1.0`, `1.5`, `2.0`).
    pub scale_factor: f32,
}

impl RemoteDisplayInfo {
    /// Synthesizes a complete display list from a peer's [`DisplaySpec`] and [`MonitorRect`]s
    /// (used both when building `TLV_TAG_DISPLAY_METADATA` and as fallback for older peers).
    #[must_use]
    pub fn from_display_and_monitors(display: &DisplaySpec, monitors: &[MonitorRect]) -> Vec<Self> {
        let scale = if display.scale_factor.is_finite() && display.scale_factor >= 1.0 {
            display.scale_factor
        } else {
            1.0
        };
        if monitors.is_empty() {
            return vec![Self {
                index: 0,
                name: "主显示器".to_owned(),
                width: display.pixel_width,
                height: display.pixel_height,
                x: 0,
                y: 0,
                is_primary: true,
                scale_factor: scale,
            }];
        }
        let has_origin_primary = monitors.iter().any(|m| m.x == 0 && m.y == 0);
        monitors
            .iter()
            .take(MAX_REMOTE_DISPLAYS)
            .enumerate()
            .map(|(i, m)| {
                let is_primary = if has_origin_primary {
                    m.x == 0 && m.y == 0
                } else {
                    i == 0
                };
                let name = if is_primary {
                    format!("显示器 {}（主屏）", i + 1)
                } else {
                    format!("显示器 {}", i + 1)
                };
                Self {
                    index: i as u32,
                    name,
                    width: m.width,
                    height: m.height,
                    x: i32::try_from(m.x).unwrap_or(i32::MAX),
                    y: i32::try_from(m.y).unwrap_or(i32::MAX),
                    is_primary,
                    scale_factor: scale,
                }
            })
            .collect()
    }
}

/// Request asking a same-Personal-Space LAN peer to broadcast a Wake-on-LAN magic packet
/// for another sleeping member of the same Personal Space.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WakeOnLanRequest {
    /// Caller-assigned correlation identifier echoed in [`WakeOnLanResult`].
    pub request_id: u64,
    /// Full hex fingerprint of the target member in the shared Personal Space.
    pub target_fingerprint: String,
    /// Optional protocol device ID of the target member (for diagnostics/UI).
    pub target_device_id: Option<DeviceId>,
    /// Target Ethernet/Wi-Fi NIC MAC address.
    pub mac_address: [u8; 6],
    /// Optional directed subnet broadcast IPv4 address (defaults to `255.255.255.255`).
    pub broadcast_ipv4: Option<[u8; 4]>,
}

/// Reply acknowledging a [`WakeOnLanRequest`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WakeOnLanResult {
    /// Echoed correlation identifier from [`WakeOnLanRequest`].
    pub request_id: u64,
    /// `true` when the UDP magic packet was dispatched on the LAN.
    pub sent: bool,
    /// Device ID of the peer that broadcast the magic packet (if proxied).
    pub proxy_device_id: Option<DeviceId>,
    /// Optional failure reason when `sent == false`.
    pub error: Option<String>,
}

/// Returns `true` when `mac` is a valid unicast, non-zero hardware MAC address eligible for Wake-on-LAN.
#[must_use]
pub const fn is_valid_wol_mac(mac: [u8; 6]) -> bool {
    let all_zero =
        mac[0] == 0 && mac[1] == 0 && mac[2] == 0 && mac[3] == 0 && mac[4] == 0 && mac[5] == 0;
    let all_ff = mac[0] == 0xff
        && mac[1] == 0xff
        && mac[2] == 0xff
        && mac[3] == 0xff
        && mac[4] == 0xff
        && mac[5] == 0xff;
    let multicast = (mac[0] & 0x01) != 0;
    !all_zero && !all_ff && !multicast
}

/// Builds a standard 102-byte IEEE Wake-on-LAN magic packet (`6 × 0xFF` + `16 × mac`).
#[must_use]
pub fn build_wol_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0u8; 102];
    packet[..6].fill(0xff);
    for i in 0..16 {
        let start = 6 + i * 6;
        packet[start..start + 6].copy_from_slice(&mac);
    }
    packet
}

/// Parses a colon- or hyphen-delimited MAC address string (e.g. `"aa:bb:cc:dd:ee:ff"`).
#[must_use]
pub fn parse_mac_address(raw: &str) -> Option<[u8; 6]> {
    let trimmed = raw.trim();
    let sep = if trimmed.contains(':') {
        ':'
    } else if trimmed.contains('-') {
        '-'
    } else {
        return None;
    };
    let mut bytes = [0u8; 6];
    let mut parts = trimmed.split(sep);
    for slot in &mut bytes {
        let hex = parts.next()?;
        if hex.len() != 2 {
            return None;
        }
        *slot = u8::from_str_radix(hex, 16).ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(bytes)
}

/// Formats a 6-byte MAC address as lowercase colon-delimited hex.
#[must_use]
pub fn format_mac_address(mac: [u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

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
