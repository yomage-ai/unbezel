//! Control Protocol v4 capability negotiation and unified handshake envelope types.
//!
//! Control Protocol v4 (`unbezel/2` ALPN, [`PROTOCOL_VERSION_V4`] = 4) replaces BOTH:
//! 1. The 10+ ad-hoc legacy v3 control stream tag bytes (`0x11..=0x1b`) with a single typed
//!    [`ControlHandshakeV4`] envelope carrying [`HandshakeMode`] and optional typed payloads.
//! 2. The 15+ post-connect fake `TableSyncRequest { circle_id: "__unbezel_cap_...__" }`
//!    capability probe packets with a single 128-bit [`ControlCapabilities`] bitmask plus a
//!    bounded forward-compatible [`CapabilityTlv`] extension list.
//!
//! All v3 (`PROTOCOL_VERSION` = 3) wire types and discriminants remain 100% unchanged so
//! `unbezel/1` peers continue to interoperate seamlessly.

use std::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, Not};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, SeqAccess, Visitor},
};

use crate::{
    WireError,
    circle::{CircleInviteOffer, SpaceAttestation},
    device::{DeviceInfo, Platform},
};

/// Wire protocol version negotiated during Control Protocol v4 (`unbezel/2`) handshakes.
pub const PROTOCOL_VERSION_V4: u16 = 4;

/// Hard upper bound on a single serialized [`ControlHandshakeV4`] wire payload (64 KiB).
///
/// Enforced before deserialization so hostile peers cannot trigger unbounded allocations.
pub const MAX_V4_HANDSHAKE_BYTES: usize = 64 * 1024;

/// Maximum number of [`CapabilityTlv`] extension entries accepted in a single handshake.
pub const MAX_CAPABILITY_TLVS: usize = 32;

/// Maximum byte length of a single [`CapabilityTlv::value`] payload (4 KiB).
pub const MAX_CAPABILITY_TLV_VALUE_BYTES: usize = 4 * 1024;

/// Maximum aggregate byte length across all [`CapabilityTlv::value`] payloads in one handshake (16 KiB).
pub const MAX_CAPABILITY_TLV_TOTAL_BYTES: usize = 16 * 1024;

/// Well-known TLV tag carrying the peer's UTF-8 semantic application version ([`crate::APP_VERSION`]).
pub const TLV_TAG_APP_VERSION: u16 = 0x0001;

/// Well-known TLV tag reserved for optional space/mesh metadata extensions.
pub const TLV_TAG_SPACE_METADATA: u16 = 0x0002;

/// Well-known TLV tag carrying multi-monitor metadata (`Vec<RemoteDisplayInfo>` encoded via postcard).
pub const TLV_TAG_DISPLAY_METADATA: u16 = 0x0003;

/// Well-known TLV tag carrying local unicast LAN MAC addresses for same-Personal-Space Wake-on-LAN
/// (packed 6-byte big-endian MAC entries, up to [`crate::MAX_WOL_MAC_ADDRS`]).
pub const TLV_TAG_WOL_MAC_ADDRS: u16 = 0x0004;

/// Extensible 128-bit capability bitmask advertised during a Control Protocol v4 handshake.
///
/// Unknown higher bits set by newer peers are preserved across serialization so forward-compatible
/// peers can safely inspect only the bits they understand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ControlCapabilities(u128);

impl ControlCapabilities {
    /// Empty capability set (no optional extensions advertised).
    pub const NONE: Self = Self(0);

    /// Unified Workspace P1–P3 messages (`WakeDisplay`, `DisplayProfileRequest`,
    /// `PrivacyCurtainRequest`, `PortalLayoutSync`). Replaces `__unbezel_cap_workspace_v1__`.
    pub const WORKSPACE_V1: Self = Self(1 << 0);

    /// Privacy-first cross-device notifications (`DeviceNotification` / `DeviceNotificationDismiss`).
    /// Replaces `__unbezel_cap_device_notify_v1__`.
    pub const DEVICE_NOTIFY: Self = Self(1 << 1);

    /// Adaptive idle heartbeat slow-down (`\0unbezel_idle_heartbeat_v1`).
    pub const IDLE_HEARTBEAT: Self = Self(1 << 2);

    /// Remote desktop task RPCs (`TaskRequest` / `TaskResponse`). Replaces `__unbezel_cap_tasks_v1__`.
    pub const TASKS: Self = Self(1 << 3);

    /// Read-only Unbezel diagnostics query (`DiagnosticsRequest` / `DiagnosticsResponse`).
    /// Replaces `__unbezel_cap_diag_v1__`.
    pub const DIAGNOSTICS: Self = Self(1 << 4);

    /// Generation-tagged entry pointer warp synchronization. Replaces `__unbezel_entry_warp_v1__`.
    pub const ENTRY_WARP: Self = Self(1 << 5);

    /// Atomic absolute-position mouse button clicks (`MouseButtonAt`).
    /// Replaces `__unbezel_mouse_button_at_v1__`.
    pub const MOUSE_BUTTON_AT: Self = Self(1 << 6);

    /// Legacy non-personal `SpaceSync` control messages. Replaces `__unbezel_cap_space_v1__`.
    pub const SPACE_SYNC: Self = Self(1 << 7);

    /// Synchronized physical screen layout (`DeskLayoutSync`). Replaces `__unbezel_cap_layout_v1__`.
    pub const LAYOUT_SYNC: Self = Self(1 << 8);

    /// Native OS file drag handoff (`FileDrag`). Replaces `__unbezel_cap_native_drag_v1__`.
    pub const FILE_DRAG: Self = Self(1 << 9);

    /// Native OS file clipboard manifest sync. Replaces `__unbezel_cap_clip_files_v1__`.
    pub const FILE_CLIPBOARD: Self = Self(1 << 10);

    /// 1-RTT inline clipboard push (`ClipboardInline`). Replaces `__unbezel_cap_clip_inline_v1__`.
    pub const CLIPBOARD_INLINE: Self = Self(1 << 11);

    /// Screen awake/asleep state reporting (`ScreenActive`). Replaces `__unbezel_cap_screen_v1__`.
    pub const SCREEN_STATE: Self = Self(1 << 12);

    /// USP encrypted live screen streaming (`StreamOffer` / `StreamAccept` / `StreamStop` / `StreamRejected`).
    /// Replaces `__unbezel_cap_usp_v1__`.
    pub const USP_STREAM: Self = Self(1 << 13);

    /// Multi-monitor topology synchronization (`DesktopMonitors`). Replaces `__unbezel_cap_monitors_v1__`.
    pub const MULTI_MONITOR: Self = Self(1 << 14);

    /// Cross-WAN P2P NAT hole-punch signaling (`WanP2pSignal`). Replaces `__unbezel_cap_wan_p2p_v1__`.
    pub const WAN_P2P: Self = Self(1 << 15);

    /// Shared Coffee Table card layout & preview metadata (`TableMetadata`).
    /// Replaces `\0unbezel/table-metadata/1`.
    pub const TABLE_METADATA: Self = Self(1 << 16);

    /// Mobile gateway table catalog subscription (`MobileTable`).
    /// Replaces `\0unbezel/mobile-table/1` (opt-in only for single-peer mobile table clients).
    pub const MOBILE_TABLE: Self = Self(1 << 17);

    /// Authenticated Phase-2 symmetric NAT traversal (`UBH2` directional keyed challenge-response).
    /// Mutually required before enabling bounded Phase-2 port spraying against a relay-attested IPv4.
    pub const WAN_P2P_SYMMETRIC_V2: Self = Self(1 << 18);

    /// Lease-governed Unicode/IME text input (`ControlMessage::InputText`) and structured
    /// controlled-side input error feedback (`ControlMessage::InputFeedback`).
    pub const INPUT_TEXT: Self = Self(1 << 19);

    /// Same-Personal-Space LAN / proxied Wake-on-LAN (`WakeOnLanRequest` / `WakeOnLanResult`
    /// and [`TLV_TAG_WOL_MAC_ADDRS`]).
    pub const WAKE_ON_LAN: Self = Self(1 << 20);

    /// Agrees with the peer on when to switch connections (`WanP2pSignal::Ready`), so a better
    /// path can replace the relay while the peer is being viewed.
    pub const PATH_HANDOFF: Self = Self(1 << 21);

    /// Mask of all capability bits currently assigned in Control Protocol v4.
    const ALL_KNOWN_BITS: u128 = (1 << 22) - 1;

    /// Constructs a capability bitmask from raw `u128` bits, preserving unknown future bits.
    #[must_use]
    pub const fn from_bits(bits: u128) -> Self {
        Self(bits)
    }

    /// Constructs a capability bitmask keeping only bits assigned in this version of the protocol.
    #[must_use]
    pub const fn from_bits_truncate(bits: u128) -> Self {
        Self(bits & Self::ALL_KNOWN_BITS)
    }

    /// Returns the raw `u128` bitmask value.
    #[must_use]
    pub const fn bits(self) -> u128 {
        self.0
    }

    /// Returns `true` when no capability bits are set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` when every bit set in `other` is also set in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns `true` when any bit set in `other` is also set in `self`.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns the bitwise union (`self | other`).
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns the bitwise intersection (`self & other`).
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Returns `self` with all bits in `other` cleared (`self & !other`).
    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// Returns the bitmask of every currently defined capability flag.
    #[must_use]
    pub const fn all_known() -> Self {
        Self(Self::ALL_KNOWN_BITS)
    }

    /// Common capability set supported by every `DeskHubRuntime` host regardless of OS platform.
    #[must_use]
    pub const fn hub_base() -> Self {
        Self(
            Self::WORKSPACE_V1.0
                | Self::DEVICE_NOTIFY.0
                | Self::IDLE_HEARTBEAT.0
                | Self::DIAGNOSTICS.0
                | Self::ENTRY_WARP.0
                | Self::MOUSE_BUTTON_AT.0
                | Self::SPACE_SYNC.0
                | Self::LAYOUT_SYNC.0
                | Self::CLIPBOARD_INLINE.0
                | Self::SCREEN_STATE.0
                | Self::USP_STREAM.0
                | Self::MULTI_MONITOR.0
                | Self::WAN_P2P.0
                | Self::WAN_P2P_SYMMETRIC_V2.0
                | Self::INPUT_TEXT.0
                | Self::WAKE_ON_LAN.0
                | Self::TABLE_METADATA.0,
        )
    }

    /// Default Control Protocol v4 capability set advertised by a hub running on `platform`.
    ///
    /// Matches the exact platform matrix previously advertised via v3 probe packets:
    /// - Desktop OSes (`Windows`, `MacOs`, `Linux`) advertise [`Self::TASKS`] and
    ///   [`Self::PATH_HANDOFF`]; mobile OSes do not.
    /// - `MacOs` and `Windows` additionally advertise [`Self::FILE_DRAG`] and [`Self::FILE_CLIPBOARD`].
    /// - [`Self::MOBILE_TABLE`] is intentionally opt-in and never set by default.
    #[must_use]
    pub const fn for_platform(platform: Platform) -> Self {
        let mut bits = Self::hub_base().0;
        if !matches!(platform, Platform::Ios | Platform::Android) {
            bits |= Self::TASKS.0 | Self::PATH_HANDOFF.0;
        }
        if matches!(platform, Platform::MacOs | Platform::Windows) {
            bits |= Self::FILE_DRAG.0 | Self::FILE_CLIPBOARD.0;
        }
        Self(bits)
    }

    /// Restricts `self` to capabilities valid for `mode`.
    ///
    /// - [`HandshakeMode::TableOnly`] links only advertise [`Self::TABLE_METADATA`].
    /// - [`HandshakeMode::PersonalPair`] and [`HandshakeMode::PersonalResume`] clear legacy
    ///   [`Self::SPACE_SYNC`] (signed personal links use the dedicated roster stream).
    /// - Non-personal links (`Standard`, `CircleInvite`, `SpaceAttest`) clear
    ///   [`Self::MULTI_MONITOR`], [`Self::WAN_P2P`], [`Self::WAN_P2P_SYMMETRIC_V2`], and
    ///   [`Self::PATH_HANDOFF`].
    #[must_use]
    pub const fn scoped_for_mode(self, mode: HandshakeMode) -> Self {
        match mode {
            HandshakeMode::TableOnly => self.intersection(Self::TABLE_METADATA),
            HandshakeMode::PersonalPair | HandshakeMode::PersonalResume => {
                self.without(Self::SPACE_SYNC)
            }
            HandshakeMode::Standard | HandshakeMode::CircleInvite | HandshakeMode::SpaceAttest => {
                self.without(Self(
                    Self::MULTI_MONITOR.0
                        | Self::WAN_P2P.0
                        | Self::WAN_P2P_SYMMETRIC_V2.0
                        | Self::PATH_HANDOFF.0
                        | Self::WAKE_ON_LAN.0,
                ))
            }
        }
    }

    /// Convenience constructor combining [`Self::for_platform`] and [`Self::scoped_for_mode`].
    #[must_use]
    pub const fn for_platform_and_mode(platform: Platform, mode: HandshakeMode) -> Self {
        Self::for_platform(platform).scoped_for_mode(mode)
    }
}

impl BitOr for ControlCapabilities {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for ControlCapabilities {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for ControlCapabilities {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for ControlCapabilities {
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

impl Not for ControlCapabilities {
    type Output = Self;

    fn not(self) -> Self::Output {
        Self(!self.0)
    }
}

/// Session admission mode carried inside [`ControlHandshakeV4`], replacing the 10+ legacy v3
/// control-stream tag bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum HandshakeMode {
    /// Open / non-signed direct desktop session.
    Standard = 0,
    /// Signed Personal Space initial pairing (`PersonalLink::Pair`).
    PersonalPair = 1,
    /// Signed Personal Space resume (`PersonalLink::Resume`), including WAN Relay circuits.
    PersonalResume = 2,
    /// Isolated Shared Coffee Table link (`table_only = true`, never enters a desk hub).
    TableOnly = 3,
    /// Direct LAN Shared Circle invitation carrying an atomic [`CircleInviteOffer`].
    CircleInvite = 4,
    /// Space-attested Shared Circle auto-connect exchanging mutual [`SpaceAttestation`]s.
    SpaceAttest = 5,
}

/// Sender role within a symmetric [`ControlHandshakeV4`] exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum HandshakeRole {
    /// Outbound initiator of the QUIC connection and control bi-stream.
    Client = 0,
    /// Inbound listener accepting the QUIC connection and control bi-stream.
    Server = 1,
}

/// Bounded Type-Length-Value extension item attached to [`ControlHandshakeV4`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CapabilityTlv {
    /// Extension tag (`0x0001..=0x7FFF` standard, `0x8000..=0xFFFF` private/experimental).
    pub tag: u16,
    /// Raw extension bytes (bounded to [`MAX_CAPABILITY_TLV_VALUE_BYTES`]).
    pub value: Vec<u8>,
}

impl CapabilityTlv {
    /// Constructs a validated TLV entry, rejecting values exceeding [`MAX_CAPABILITY_TLV_VALUE_BYTES`].
    pub fn new(tag: u16, value: Vec<u8>) -> Result<Self, WireError> {
        if value.len() > MAX_CAPABILITY_TLV_VALUE_BYTES {
            return Err(WireError::InvalidHandshake(format!(
                "capability TLV tag {tag:#06x} value length {} exceeds limit {MAX_CAPABILITY_TLV_VALUE_BYTES}",
                value.len()
            )));
        }
        Ok(Self { tag, value })
    }
}

fn deserialize_bounded_tlv_bytes<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
where
    D: Deserializer<'de>,
{
    struct BoundedBytesVisitor;

    impl<'de> Visitor<'de> for BoundedBytesVisitor {
        type Value = Vec<u8>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "a byte sequence of at most {MAX_CAPABILITY_TLV_VALUE_BYTES} bytes"
            )
        }

        fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
            if v.len() > MAX_CAPABILITY_TLV_VALUE_BYTES {
                return Err(E::custom(format!(
                    "capability TLV value length {} exceeds limit {MAX_CAPABILITY_TLV_VALUE_BYTES}",
                    v.len()
                )));
            }
            Ok(v.to_vec())
        }

        fn visit_byte_buf<E: de::Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
            if v.len() > MAX_CAPABILITY_TLV_VALUE_BYTES {
                return Err(E::custom(format!(
                    "capability TLV value length {} exceeds limit {MAX_CAPABILITY_TLV_VALUE_BYTES}",
                    v.len()
                )));
            }
            Ok(v)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            if let Some(hint) = seq.size_hint()
                && hint > MAX_CAPABILITY_TLV_VALUE_BYTES
            {
                return Err(de::Error::custom(format!(
                    "capability TLV value length {hint} exceeds limit {MAX_CAPABILITY_TLV_VALUE_BYTES}"
                )));
            }
            let cap = seq
                .size_hint()
                .unwrap_or(0)
                .min(MAX_CAPABILITY_TLV_VALUE_BYTES);
            let mut out = Vec::with_capacity(cap);
            while let Some(b) = seq.next_element::<u8>()? {
                if out.len() >= MAX_CAPABILITY_TLV_VALUE_BYTES {
                    return Err(de::Error::custom(format!(
                        "capability TLV value exceeds limit {MAX_CAPABILITY_TLV_VALUE_BYTES}"
                    )));
                }
                out.push(b);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_seq(BoundedBytesVisitor)
}

impl<'de> Deserialize<'de> for CapabilityTlv {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawTlv {
            tag: u16,
            #[serde(deserialize_with = "deserialize_bounded_tlv_bytes")]
            value: Vec<u8>,
        }

        let raw = RawTlv::deserialize(deserializer)?;
        Ok(Self {
            tag: raw.tag,
            value: raw.value,
        })
    }
}

fn deserialize_bounded_tlvs<'de, D>(deserializer: D) -> Result<Vec<CapabilityTlv>, D::Error>
where
    D: Deserializer<'de>,
{
    struct BoundedTlvsVisitor;

    impl<'de> Visitor<'de> for BoundedTlvsVisitor {
        type Value = Vec<CapabilityTlv>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "at most {MAX_CAPABILITY_TLVS} capability TLVs totaling at most {MAX_CAPABILITY_TLV_TOTAL_BYTES} bytes"
            )
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            if let Some(hint) = seq.size_hint()
                && hint > MAX_CAPABILITY_TLVS
            {
                return Err(de::Error::custom(format!(
                    "capability TLV count {hint} exceeds limit {MAX_CAPABILITY_TLVS}"
                )));
            }
            let cap = seq.size_hint().unwrap_or(0).min(MAX_CAPABILITY_TLVS);
            let mut out = Vec::with_capacity(cap);
            let mut total_bytes = 0usize;
            while let Some(tlv) = seq.next_element::<CapabilityTlv>()? {
                if out.len() >= MAX_CAPABILITY_TLVS {
                    return Err(de::Error::custom(format!(
                        "capability TLV count exceeds limit {MAX_CAPABILITY_TLVS}"
                    )));
                }
                total_bytes = total_bytes.checked_add(tlv.value.len()).ok_or_else(|| {
                    de::Error::custom("capability TLV total byte length overflow")
                })?;
                if total_bytes > MAX_CAPABILITY_TLV_TOTAL_BYTES {
                    return Err(de::Error::custom(format!(
                        "capability TLV aggregate size {total_bytes} exceeds limit {MAX_CAPABILITY_TLV_TOTAL_BYTES}"
                    )));
                }
                out.push(tlv);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_seq(BoundedTlvsVisitor)
}

/// Unified Control Protocol v4 handshake envelope exchanged symmetrically at the start of an
/// `unbezel/2` QUIC control stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlHandshakeV4 {
    /// Wire protocol version (`PROTOCOL_VERSION_V4` = 4).
    pub protocol_version: u16,
    /// Sender role (`Client` or `Server`).
    pub role: HandshakeRole,
    /// Session admission mode replacing the legacy v3 stream-tag matrix.
    pub mode: HandshakeMode,
    /// Spatial device descriptor for the sender.
    pub device: DeviceInfo,
    /// Extensible 128-bit control capability bitmask.
    pub capabilities: ControlCapabilities,
    /// Optional 128-bit companion bulk-lane (`unbezel-bulk/1`) pairing token (client -> server only).
    pub bulk_pair_token: Option<[u8; 16]>,
    /// Optional atomic Shared Circle invite (`mode == HandshakeMode::CircleInvite`, client -> server).
    pub circle_invite: Option<Box<CircleInviteOffer>>,
    /// Optional cryptographic space attestation (`mode == HandshakeMode::SpaceAttest`, mutual).
    pub space_attestation: Option<Box<SpaceAttestation>>,
    /// Bounded forward-compatible TLV extensions.
    #[serde(deserialize_with = "deserialize_bounded_tlvs")]
    pub tlvs: Vec<CapabilityTlv>,
}

impl ControlHandshakeV4 {
    /// Constructs a minimal v4 handshake envelope with default [`TLV_TAG_APP_VERSION`] attached.
    #[must_use]
    pub fn new(
        role: HandshakeRole,
        mode: HandshakeMode,
        device: DeviceInfo,
        capabilities: ControlCapabilities,
    ) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION_V4,
            role,
            mode,
            device,
            capabilities,
            bulk_pair_token: None,
            circle_invite: None,
            space_attestation: None,
            tlvs: vec![CapabilityTlv {
                tag: TLV_TAG_APP_VERSION,
                value: crate::APP_VERSION.as_bytes().to_vec(),
            }],
        }
    }

    /// Returns the first TLV payload matching `tag`, if present.
    #[must_use]
    pub fn tlv(&self, tag: u16) -> Option<&[u8]> {
        self.tlvs
            .iter()
            .find(|entry| entry.tag == tag)
            .map(|entry| entry.value.as_slice())
    }

    /// Appends a bounded TLV entry, enforcing per-entry and aggregate TLV size limits.
    pub fn push_tlv(&mut self, tag: u16, value: Vec<u8>) -> Result<(), WireError> {
        if self.tlvs.len() >= MAX_CAPABILITY_TLVS {
            return Err(WireError::InvalidHandshake(format!(
                "capability TLV count exceeds limit {MAX_CAPABILITY_TLVS}"
            )));
        }
        let tlv = CapabilityTlv::new(tag, value)?;
        let current_total: usize = self.tlvs.iter().map(|t| t.value.len()).sum();
        let next_total = current_total.saturating_add(tlv.value.len());
        if next_total > MAX_CAPABILITY_TLV_TOTAL_BYTES {
            return Err(WireError::InvalidHandshake(format!(
                "capability TLV aggregate size {next_total} exceeds limit {MAX_CAPABILITY_TLV_TOTAL_BYTES}"
            )));
        }
        self.tlvs.push(tlv);
        Ok(())
    }

    /// Validates structural bounds and role/mode field consistency.
    ///
    /// Note: `protocol_version` matching is intentionally left to the transport layer so callers
    /// can emit a structured `VersionMismatch` error carrying local vs remote version numbers.
    pub fn validate(&self) -> Result<(), WireError> {
        if self.tlvs.len() > MAX_CAPABILITY_TLVS {
            return Err(WireError::InvalidHandshake(format!(
                "capability TLV count {} exceeds limit {MAX_CAPABILITY_TLVS}",
                self.tlvs.len()
            )));
        }
        let mut total_tlv_bytes = 0usize;
        for tlv in &self.tlvs {
            if tlv.value.len() > MAX_CAPABILITY_TLV_VALUE_BYTES {
                return Err(WireError::InvalidHandshake(format!(
                    "capability TLV tag {:#06x} value length {} exceeds limit {MAX_CAPABILITY_TLV_VALUE_BYTES}",
                    tlv.tag,
                    tlv.value.len()
                )));
            }
            total_tlv_bytes = total_tlv_bytes
                .checked_add(tlv.value.len())
                .ok_or_else(|| {
                    WireError::InvalidHandshake("capability TLV aggregate length overflow".into())
                })?;
            if total_tlv_bytes > MAX_CAPABILITY_TLV_TOTAL_BYTES {
                return Err(WireError::InvalidHandshake(format!(
                    "capability TLV aggregate size {total_tlv_bytes} exceeds limit {MAX_CAPABILITY_TLV_TOTAL_BYTES}"
                )));
            }
        }

        if self.bulk_pair_token.is_some()
            && (self.role == HandshakeRole::Server || self.mode == HandshakeMode::TableOnly)
        {
            return Err(WireError::InvalidHandshake(
                "bulk_pair_token is only permitted on non-table client handshakes".into(),
            ));
        }

        match self.mode {
            HandshakeMode::CircleInvite => {
                if self.role == HandshakeRole::Client && self.circle_invite.is_none() {
                    return Err(WireError::InvalidHandshake(
                        "CircleInvite client handshake requires circle_invite payload".into(),
                    ));
                }
                if self.role == HandshakeRole::Server && self.circle_invite.is_some() {
                    return Err(WireError::InvalidHandshake(
                        "CircleInvite server handshake must not carry circle_invite payload".into(),
                    ));
                }
                if self.space_attestation.is_some() {
                    return Err(WireError::InvalidHandshake(
                        "CircleInvite handshake must not carry space_attestation".into(),
                    ));
                }
            }
            HandshakeMode::SpaceAttest => {
                if self.space_attestation.is_none() {
                    return Err(WireError::InvalidHandshake(
                        "SpaceAttest handshake requires space_attestation payload".into(),
                    ));
                }
                if self.circle_invite.is_some() {
                    return Err(WireError::InvalidHandshake(
                        "SpaceAttest handshake must not carry circle_invite".into(),
                    ));
                }
            }
            HandshakeMode::Standard
            | HandshakeMode::PersonalPair
            | HandshakeMode::PersonalResume
            | HandshakeMode::TableOnly => {
                if self.circle_invite.is_some() || self.space_attestation.is_some() {
                    return Err(WireError::InvalidHandshake(format!(
                        "{:?} handshake must not carry circle_invite or space_attestation",
                        self.mode
                    )));
                }
            }
        }

        Ok(())
    }
}

/// Validates and encodes a [`ControlHandshakeV4`] frame with strict size bounds.
pub fn encode_v4_handshake(hs: &ControlHandshakeV4) -> Result<Vec<u8>, WireError> {
    hs.validate()?;
    let bytes = crate::encode_frame(hs)?;
    if bytes.len() > MAX_V4_HANDSHAKE_BYTES {
        return Err(WireError::InvalidHandshake(format!(
            "encoded v4 handshake size {} exceeds limit {MAX_V4_HANDSHAKE_BYTES}",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Decodes and validates a [`ControlHandshakeV4`] frame, rejecting oversized payloads,
/// unbounded TLV counts/sizes, trailing garbage bytes, and inconsistent role/mode fields.
pub fn decode_v4_handshake(bytes: &[u8]) -> Result<ControlHandshakeV4, WireError> {
    if bytes.len() > MAX_V4_HANDSHAKE_BYTES {
        return Err(WireError::InvalidHandshake(format!(
            "v4 handshake frame size {} exceeds limit {MAX_V4_HANDSHAKE_BYTES}",
            bytes.len()
        )));
    }
    let (hs, trailing): (ControlHandshakeV4, &[u8]) =
        postcard::take_from_bytes(bytes).map_err(WireError::Decode)?;
    if !trailing.is_empty() {
        return Err(WireError::InvalidHandshake(format!(
            "v4 handshake frame has {} unexpected trailing byte(s)",
            trailing.len()
        )));
    }
    hs.validate()?;
    Ok(hs)
}

/// Encodes up to [`crate::MAX_REMOTE_DISPLAYS`] display descriptors into a bounded
/// [`TLV_TAG_DISPLAY_METADATA`] payload.
pub fn encode_display_metadata_tlv(
    displays: &[crate::RemoteDisplayInfo],
) -> Result<Vec<u8>, WireError> {
    let bounded: Vec<crate::RemoteDisplayInfo> = displays
        .iter()
        .take(crate::MAX_REMOTE_DISPLAYS)
        .cloned()
        .collect();
    let bytes = crate::encode_frame(&bounded)?;
    if bytes.len() > MAX_CAPABILITY_TLV_VALUE_BYTES {
        return Err(WireError::InvalidHandshake(format!(
            "display metadata TLV size {} exceeds limit {MAX_CAPABILITY_TLV_VALUE_BYTES}",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Decodes a [`TLV_TAG_DISPLAY_METADATA`] payload, rejecting oversized or trailing-byte inputs.
pub fn decode_display_metadata_tlv(
    bytes: &[u8],
) -> Result<Vec<crate::RemoteDisplayInfo>, WireError> {
    if bytes.len() > MAX_CAPABILITY_TLV_VALUE_BYTES {
        return Err(WireError::InvalidHandshake(format!(
            "display metadata TLV size {} exceeds limit {MAX_CAPABILITY_TLV_VALUE_BYTES}",
            bytes.len()
        )));
    }
    let (displays, trailing): (Vec<crate::RemoteDisplayInfo>, &[u8]) =
        postcard::take_from_bytes(bytes).map_err(WireError::Decode)?;
    if !trailing.is_empty() {
        return Err(WireError::InvalidHandshake(format!(
            "display metadata TLV has {} unexpected trailing byte(s)",
            trailing.len()
        )));
    }
    if displays.len() > crate::MAX_REMOTE_DISPLAYS {
        return Err(WireError::InvalidHandshake(format!(
            "display metadata TLV count {} exceeds limit {}",
            displays.len(),
            crate::MAX_REMOTE_DISPLAYS
        )));
    }
    Ok(displays)
}

/// Encodes unique valid unicast MAC addresses into a compact [`TLV_TAG_WOL_MAC_ADDRS`] payload.
pub fn encode_wol_macs_tlv(macs: &[[u8; 6]]) -> Result<Vec<u8>, WireError> {
    let mut unique: Vec<[u8; 6]> = Vec::new();
    for &mac in macs {
        if !crate::is_valid_wol_mac(mac) || unique.contains(&mac) {
            continue;
        }
        unique.push(mac);
        if unique.len() >= crate::MAX_WOL_MAC_ADDRS {
            break;
        }
    }
    let mut out = Vec::with_capacity(unique.len() * 6);
    for mac in unique {
        out.extend_from_slice(&mac);
    }
    Ok(out)
}

/// Decodes a [`TLV_TAG_WOL_MAC_ADDRS`] payload, filtering out malformed or invalid addresses.
pub fn decode_wol_macs_tlv(bytes: &[u8]) -> Result<Vec<[u8; 6]>, WireError> {
    if !bytes.len().is_multiple_of(6) || bytes.len() > crate::MAX_WOL_MAC_ADDRS * 6 {
        return Err(WireError::InvalidHandshake(format!(
            "invalid WoL MAC TLV byte length {}",
            bytes.len()
        )));
    }
    let mut out = Vec::with_capacity(bytes.len() / 6);
    for &mac in bytes.as_chunks::<6>().0 {
        if crate::is_valid_wol_mac(mac) && !out.contains(&mac) {
            out.push(mac);
        }
    }
    Ok(out)
}
