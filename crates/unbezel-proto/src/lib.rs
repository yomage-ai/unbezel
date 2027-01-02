//! Platform-neutral wire protocol and core domain types for `unbezel`.
//!
//! Centered around four first-class citizens:
//! - [`device`]: Spatial devices with physical millimeter dimensions and roles.
//! - [`focus`]: Unified attention / focus ownership across the desk space.
//! - [`stream`]: Typed capability streams mapped to QUIC channel classes.
//! - [`payload`]: Spatial payloads unifying lazy clipboard offers and edge shelf items.

#![forbid(unsafe_code)]

pub mod agent;
pub mod circle;
pub mod device;
pub mod diag;
pub mod focus;
pub mod input;
mod monitor;
pub use monitor::MonitorRect;
pub mod notify;
pub mod ops;
pub mod payload;
pub mod stream;
pub mod update;
pub mod v4;
pub mod workspace;

use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;

pub use agent::{
    AgentAction, AgentActionResponse, AgentKeyboardAction, AgentPointerAction, AgentStateSnapshot,
    AgentUiAction, CapturedScreen, DeviceGlobalAction, ImageFormat, ScreenCaptureRequest,
    ScreenRegion, UiNode, UiScrollDirection, UiTreeRequest, UiTreeResponse,
};
pub use circle::{
    AuthorizedSpace, CircleInviteOffer, CircleInviteReply, CirclePreset, CircleSyncEntry,
    ClipboardIsolation, ControlLeaseInfo, DEFAULT_CIRCLE_ID, DeskLayoutSync, DeviceMode,
    MobileTable, PeerAccessPolicy, PeerRelation, PersonalSpaceSync, SharedTableItem,
    SharedTableKind, SpaceAttestation, SpaceSyncMessage, TableContent, TableLayout, TableMetadata,
};
pub use device::{DeviceCapabilities, DeviceId, DeviceInfo, DeviceRole, DisplaySpec, Platform};
pub use diag::{RemoteDiagnosticsResponse, UnbezelLogEntry};
pub use focus::{Edge, FocusReason, FocusState};
pub use input::{
    ALL_MODIFIER_KEYS, ButtonState, ControlMessage, DatagramFrame, KeyCode, KeyState,
    MODIFIER_ALT_LEFT, MODIFIER_ALT_RIGHT, MODIFIER_CONTROL_LEFT, MODIFIER_CONTROL_RIGHT,
    MODIFIER_META_LEFT, MODIFIER_META_RIGHT, MODIFIER_SHIFT_LEFT, MODIFIER_SHIFT_RIGHT,
    MouseButton, WanP2pSignal, is_modifier_in_mask, modifier_mask_from_keys,
};
pub use notify::{
    DEVICE_NOTIFY_CAP_PROBE, DeviceNotification, DeviceNotificationDismiss,
    MAX_NOTIFICATION_APP_ID_BYTES, MAX_NOTIFICATION_APP_NAME_BYTES, MAX_NOTIFICATION_ID_BYTES,
    MAX_NOTIFICATION_SUMMARY_BYTES, NotificationKind, NotificationValidationError,
    is_forbidden_notify_char, sanitize_notify_identifier, sanitize_notify_label,
    truncate_utf8_bytes,
};
pub use ops::{
    ActivityRecord, CallerIdentity, CallerKind, CapabilityKind, CapabilityStatus, CommandOutcome,
    DenialReason, DeviceCapabilityReport, FileOpResponse, FileReadRequest, FileWritePrepareRequest,
    OverwritePolicy, PermissionPolicy, RemoteCommandRequest, RemoteCommandResult,
};
pub use payload::{FileEntry, InlineClipboard, PayloadId, PayloadKind, PayloadOffer, ShelfItem};
pub use stream::{ChannelClass, StreamKind, StreamRoute};
pub use update::{DeviceUpdateStatus, UpdateStage, UpdateTriggerRequest};
pub use v4::{
    CapabilityTlv, ControlCapabilities, ControlHandshakeV4, HandshakeMode, HandshakeRole,
    MAX_CAPABILITY_TLV_TOTAL_BYTES, MAX_CAPABILITY_TLV_VALUE_BYTES, MAX_CAPABILITY_TLVS,
    MAX_V4_HANDSHAKE_BYTES, PROTOCOL_VERSION_V4, TLV_TAG_APP_VERSION, TLV_TAG_DISPLAY_METADATA,
    TLV_TAG_SPACE_METADATA, TLV_TAG_WOL_MAC_ADDRS, decode_display_metadata_tlv,
    decode_v4_handshake, decode_wol_macs_tlv, encode_display_metadata_tlv, encode_v4_handshake,
    encode_wol_macs_tlv,
};
pub use workspace::{
    DisplayProfileAck, DisplayProfileRequest, EdgePortalSlot, MAX_INPUT_TEXT_BYTES,
    MAX_REMOTE_DISPLAYS, MAX_WOL_MAC_ADDRS, PortalLayoutSync, PrivacyCurtainConfig,
    PrivacyCurtainState, RemoteDisplayInfo, RemoteInputErrorCode, WakeDisplay, WakeDisplayResult,
    WakeOnLanRequest, WakeOnLanResult, build_wol_magic_packet, format_mac_address,
    is_valid_wol_mac, parse_mac_address,
};

/// Wire protocol version negotiated during `Hello` and advertised on LAN discovery.
///
/// - v1: Initial single-space KVM / clipboard / spatial shelf protocol.
/// - v2: Personal space + shared circles, per-peer clipboard isolation, shared-device control
///   leases, and multi-copy Shared Coffee Table (共享茶几).
/// - v3: Direct LAN point-to-point Shared Circle invitations (`CircleInviteOffer`/`CircleInviteReply`).
pub const PROTOCOL_VERSION: u16 = 3;

/// Semantic application version shared across desktop, CLI, and protocol diagnostics.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Wire encoding/decoding errors.
#[derive(Debug, Error)]
pub enum WireError {
    #[error("failed to encode wire frame: {0}")]
    Encode(#[from] postcard::Error),
    #[error("failed to decode wire frame: {0}")]
    Decode(postcard::Error),
    #[error("invalid control handshake frame: {0}")]
    InvalidHandshake(String),
}

/// Encodes any protocol message into a caller-provided stack/reusable buffer
/// with **zero heap allocations**.
pub fn encode_frame_into<'a, T: Serialize>(
    value: &T,
    buf: &'a mut [u8],
) -> Result<&'a mut [u8], WireError> {
    postcard::to_slice(value, buf).map_err(WireError::Encode)
}

/// Encodes any protocol message into a compact binary payload using `postcard`.
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, WireError> {
    postcard::to_allocvec(value).map_err(WireError::Encode)
}

/// Decodes a compact binary payload created by [`encode_frame`].
pub fn decode_frame<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, WireError> {
    postcard::from_bytes(bytes).map_err(WireError::Decode)
}

/// Decodes a compact binary payload created by [`encode_frame`] and returns any trailing
/// forward-compatible extension bytes unconsumed by the base struct.
pub fn decode_frame_with_remainder<'a, T: serde::Deserialize<'a>>(
    bytes: &'a [u8],
) -> Result<(T, &'a [u8]), WireError> {
    postcard::take_from_bytes(bytes).map_err(WireError::Decode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_control_and_datagram_frames() {
        let win = DeviceInfo::new(
            DeviceId::new("win-main"),
            "Windows Workstation",
            Platform::Windows,
            DeviceRole::Control,
            DisplaySpec::from_diagonal_inches(3840, 2160, 27.0, 1.5),
            DeviceCapabilities::desktop_full(),
        );

        let hello = ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            device: win,
        };
        let encoded = encode_frame(&hello).expect("encode hello");
        let decoded: ControlMessage = decode_frame(&encoded).expect("decode hello");
        assert_eq!(decoded, hello);

        let delta = DatagramFrame::PointerDelta {
            seq: 42,
            dx: 12.5,
            dy: -3.25,
        };
        let bytes = encode_frame(&delta).expect("encode delta");
        assert!(bytes.len() <= 16, "pointer datagram should remain tiny");
        let decoded_delta: DatagramFrame = decode_frame(&bytes).expect("decode delta");
        assert_eq!(decoded_delta, delta);

        // Wave-2 appended variants roundtrip and compact wire sizes.
        let mod_sync = ControlMessage::ModifierSync {
            mask: MODIFIER_SHIFT_LEFT | MODIFIER_META_RIGHT,
        };
        let mod_bytes = encode_frame(&mod_sync).expect("encode modifier sync");
        assert!(mod_bytes.len() <= 4, "ModifierSync must stay tiny on wire");
        assert_eq!(
            decode_frame::<ControlMessage>(&mod_bytes).expect("decode modifier sync"),
            mod_sync
        );

        let disp = DisplaySpec::from_diagonal_inches(3840, 2160, 32.0, 2.0);
        let disp_msg = ControlMessage::DisplayMetricsUpdated(disp);
        let disp_bytes = encode_frame(&disp_msg).expect("encode display update");
        assert_eq!(
            decode_frame::<ControlMessage>(&disp_bytes).expect("decode display update"),
            disp_msg
        );

        let mask = modifier_mask_from_keys(&[
            KeyCode::ShiftLeft,
            KeyCode::KeyA,
            KeyCode::AltRight,
            KeyCode::MetaLeft,
        ]);
        assert_eq!(
            mask,
            MODIFIER_SHIFT_LEFT | MODIFIER_ALT_RIGHT | MODIFIER_META_LEFT
        );
        assert!(is_modifier_in_mask(KeyCode::ShiftLeft, mask));
        assert!(is_modifier_in_mask(KeyCode::AltRight, mask));
        assert!(is_modifier_in_mask(KeyCode::MetaLeft, mask));
        assert!(!is_modifier_in_mask(KeyCode::ControlLeft, mask));
        assert!(!is_modifier_in_mask(KeyCode::KeyA, mask));
    }

    #[test]
    fn roundtrip_circle_lease_and_shared_table_messages() {
        let personal = PeerAccessPolicy::for_relation(PeerRelation::Personal);
        assert!(personal.allows_clipboard_auto_sync());
        assert!(personal.input_control);

        let shared = PeerAccessPolicy::for_relation(PeerRelation::SharedDevice);
        assert!(!shared.allows_clipboard_auto_sync());
        assert!(!shared.allows_clipboard_fetch());
        assert!(shared.input_control);
        assert!(shared.shared_table);

        let member = PeerAccessPolicy::for_relation(PeerRelation::CircleMember);
        assert!(!member.allows_clipboard_auto_sync());
        assert!(!member.allows_clipboard_fetch());
        assert!(!member.input_control);
        assert!(member.shared_table);

        let item = SharedTableItem {
            id: PayloadId(77),
            circle_id: "CR-1122-3344".to_owned(),
            source: DeviceId::new("mac-dev"),
            source_fingerprint: "AA11-BB22-CC33".to_owned(),
            owner_label: "我".to_owned(),
            note: Some("周末照片".to_owned()),
            kind: SharedTableKind::Files {
                entries: vec![FileEntry {
                    relative_path: "photos/img1.jpg".to_owned(),
                    size_bytes: 12345,
                    is_dir: false,
                }],
            },
            total_bytes: 12345,
            created_at_ms: 1000,
            expires_at_ms: Some(2000),
        };
        assert!(!item.is_expired(1500));
        assert!(item.is_expired(2000));

        let msgs = [
            ControlMessage::ControlBusy {
                holder: DeviceId::new("mac-dev"),
                holder_label: "我".to_owned(),
            },
            ControlMessage::ControlLeaseChanged(ControlLeaseInfo {
                holder: Some(DeviceId::new("mac-dev")),
                holder_label: Some("我".to_owned()),
                acquired_at_ms: 1000,
            }),
            ControlMessage::TableSyncRequest {
                circle_id: "CR-1122-3344".to_owned(),
            },
            ControlMessage::TableSyncSnapshot {
                circle_id: "CR-1122-3344".to_owned(),
                items: vec![item.clone()],
            },
            ControlMessage::TableItemPublished(Box::new(item)),
            ControlMessage::TableItemRemoved {
                circle_id: "CR-1122-3344".to_owned(),
                payload_id: PayloadId(77),
            },
            ControlMessage::TableItemTake {
                circle_id: "CR-1122-3344".to_owned(),
                payload_id: PayloadId(77),
            },
            ControlMessage::AppUpdateQuery,
            ControlMessage::AppUpdateStatus(Box::new(DeviceUpdateStatus {
                device: DeviceId::new("mac-dev"),
                platform: Platform::MacOs,
                target_arch: "darwin-aarch64".to_owned(),
                current_version: "0.1.0".to_owned(),
                available_version: Some("0.2.0".to_owned()),
                release_notes: Some("Bug fixes".to_owned()),
                stage: UpdateStage::Downloading,
                downloaded_bytes: 1024,
                total_bytes: 4096,
                message: None,
                self_update_supported: true,
                updated_at_ms: 12345,
            })),
            ControlMessage::AppUpdateTrigger(Box::new(UpdateTriggerRequest {
                request_id: 9,
                target_version: Some("0.2.0".to_owned()),
                channel: "stable".to_owned(),
                manifest_url: Some("https://example.com/latest.json".to_owned()),
                check_only: false,
            })),
        ];
        for msg in msgs {
            let bytes = encode_frame(&msg).expect("encode circle msg");
            let decoded: ControlMessage = decode_frame(&bytes).expect("decode circle msg");
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn roundtrip_circle_invite_messages() {
        let msgs = [
            ControlMessage::CircleInviteOffer(Box::new(CircleInviteOffer {
                invite_id: 42,
                circle_id: "CR-HOME-1234".to_owned(),
                name: "我家".to_owned(),
                preset: CirclePreset::Home,
                inviter_owner: "小熊".to_owned(),
                expires_at_ms: None,
            })),
            ControlMessage::CircleInviteReply(CircleInviteReply {
                invite_id: 42,
                circle_id: "CR-HOME-1234".to_owned(),
                accepted: true,
                as_shared_device: false,
            }),
        ];
        for msg in msgs {
            let bytes = encode_frame(&msg).expect("encode circle invite msg");
            let decoded: ControlMessage = decode_frame(&bytes).expect("decode circle invite msg");
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn usp_stream_control_variants_append_only_and_roundtrip() {
        // Verify existing postcard discriminants did NOT shift.
        let hb_bytes = encode_frame(&ControlMessage::Heartbeat { sent_at_ms: 1 }).unwrap();
        assert_eq!(hb_bytes[0], 1, "Heartbeat variant index must remain 1");
        let release_bytes = encode_frame(&ControlMessage::ReleaseAllInputs).unwrap();
        assert_eq!(
            release_bytes,
            vec![7],
            "ReleaseAllInputs variant index must remain 7"
        );
        let screen_active_bytes = encode_frame(&ControlMessage::ScreenActive(true)).unwrap();
        assert_eq!(
            screen_active_bytes[0], 51,
            "ScreenActive variant index must remain 51"
        );
        let desktop_monitors_bytes = encode_frame(&ControlMessage::DesktopMonitors(
            DisplaySpec::from_diagonal_inches(1920, 1080, 24.0, 1.0),
            Vec::new(),
        ))
        .unwrap();
        assert_eq!(
            desktop_monitors_bytes[0], 52,
            "DesktopMonitors variant index must remain 52"
        );

        let usp_msgs: [(u8, ControlMessage); 5] = [
            (
                53,
                ControlMessage::StreamOffer {
                    session_id: 0x1122_3344_5566_7788,
                    udp_port: 54_800,
                    offer_bytes: vec![1, 2, 3, 4, 5],
                },
            ),
            (
                54,
                ControlMessage::StreamAccept {
                    session_id: 0x1122_3344_5566_7788,
                    udp_port: 54_801,
                    accept_bytes: vec![9, 8, 7],
                },
            ),
            (
                55,
                ControlMessage::StreamStop {
                    session_id: 0x1122_3344_5566_7788,
                    reason: Some("viewer closed".to_owned()),
                },
            ),
            (
                55,
                ControlMessage::StreamStop {
                    session_id: 99,
                    reason: None,
                },
            ),
            (
                56,
                ControlMessage::StreamRejected {
                    session_id: 0x1122_3344_5566_7788,
                    reason: "user_denied: remote screen viewing disabled".to_owned(),
                },
            ),
        ];

        for (expected_tag, msg) in usp_msgs {
            let bytes = encode_frame(&msg).expect("encode USP control message");
            assert_eq!(
                bytes[0], expected_tag,
                "USP variant discriminant shifted for {msg:?}"
            );
            let decoded: ControlMessage = decode_frame(&bytes).expect("decode USP control message");
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn ui_tree_and_ui_action_variants_append_only_and_roundtrip() {
        // Appended UI tree variants must occupy tags 57 and 58 without shifting earlier tags.
        let ui_req = ControlMessage::UiTreeRequest(Box::new(UiTreeRequest {
            request_id: 7,
            max_depth: Some(12),
            include_invisible: false,
        }));
        let ui_req_bytes = encode_frame(&ui_req).expect("encode UiTreeRequest");
        assert_eq!(ui_req_bytes[0], 57);
        assert_eq!(
            decode_frame::<ControlMessage>(&ui_req_bytes).expect("decode UiTreeRequest"),
            ui_req
        );

        let ui_resp = ControlMessage::UiTreeResponse(Box::new(UiTreeResponse {
            request_id: 7,
            ok: true,
            foreground_package: Some("com.example.app".to_owned()),
            display_width: 1080,
            display_height: 2400,
            nodes: vec![UiNode {
                id: 1,
                class_name: "android.widget.Button".to_owned(),
                package_name: Some("com.example.app".to_owned()),
                view_id: Some("com.example.app:id/submit".to_owned()),
                text: Some("Submit".to_owned()),
                content_desc: None,
                bounds: [100, 200, 400, 300],
                clickable: true,
                editable: false,
                scrollable: false,
                checkable: false,
                checked: false,
                enabled: true,
                focused: false,
                selected: false,
                visible: true,
                children: Vec::new(),
            }],
            error: None,
        }));
        let ui_resp_bytes = encode_frame(&ui_resp).expect("encode UiTreeResponse");
        assert_eq!(ui_resp_bytes[0], 58);
        assert_eq!(
            decode_frame::<ControlMessage>(&ui_resp_bytes).expect("decode UiTreeResponse"),
            ui_resp
        );

        let ui_action = AgentAction::UiAction(AgentUiAction::ClickNode {
            view_id: Some("com.example.app:id/submit".to_owned()),
            text: Some("Submit".to_owned()),
            content_desc: None,
            index: 0,
        });
        let action_bytes = encode_frame(&ui_action).expect("encode AgentAction::UiAction");
        assert_eq!(
            action_bytes[0], 4,
            "AgentAction::UiAction must stay appended at tag 4"
        );
        assert_eq!(
            decode_frame::<AgentAction>(&action_bytes).expect("decode AgentAction::UiAction"),
            ui_action
        );
    }

    fn decode_empty_map<T: DeserializeOwned>() -> T {
        struct EmptyMap;
        impl<'de> serde::de::MapAccess<'de> for EmptyMap {
            type Error = serde::de::value::Error;
            fn next_key_seed<K: serde::de::DeserializeSeed<'de>>(
                &mut self,
                _: K,
            ) -> Result<Option<K::Value>, Self::Error> {
                Ok(None)
            }
            fn next_value_seed<V: serde::de::DeserializeSeed<'de>>(
                &mut self,
                _: V,
            ) -> Result<V::Value, Self::Error> {
                unreachable!()
            }
        }
        struct EmptyMapDe;
        impl<'de> serde::Deserializer<'de> for EmptyMapDe {
            type Error = serde::de::value::Error;
            fn deserialize_any<V: serde::de::Visitor<'de>>(
                self,
                visitor: V,
            ) -> Result<V::Value, Self::Error> {
                visitor.visit_map(EmptyMap)
            }
            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
                bytes byte_buf option unit unit_struct newtype_struct seq tuple
                tuple_struct map struct enum identifier ignored_any
            }
        }
        T::deserialize(EmptyMapDe).expect("struct with #[serde(default)] must accept empty map")
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn unified_workspace_p1_p3_variants_append_only_roundtrip_and_serde_default() {
        // Verify tag 61 (WanP2pSignal) did not shift and new variants occupy 62..=68.
        let p2p_bytes = encode_frame(&ControlMessage::WanP2pSignal(Box::new(
            WanP2pSignal::Reject {
                attempt_id: 1,
                reason: "test".to_owned(),
            },
        )))
        .expect("encode WanP2pSignal");
        assert_eq!(p2p_bytes[0], 61, "WanP2pSignal discriminant must remain 61");

        let slot_top = EdgePortalSlot::new(Edge::Left, 0.0, 0.5).expect("valid top slot");
        let slot_bottom = EdgePortalSlot::new(Edge::Left, 0.5, 1.0).expect("valid bottom slot");
        assert!(!slot_top.overlaps(&slot_bottom));
        assert!(slot_top.contains_ratio_partition(0.0));
        assert!(slot_top.contains_ratio_partition(0.499));
        assert!(!slot_top.contains_ratio_partition(0.5));
        assert!(slot_bottom.contains_ratio_partition(0.5));
        assert!(slot_bottom.contains_ratio_partition(1.0));
        assert!(EdgePortalSlot::new(Edge::Left, 0.5, 0.5).is_none());
        assert!(EdgePortalSlot::new(Edge::Left, f32::NAN, 1.0).is_none());
        let clamped = EdgePortalSlot::new(Edge::Top, -0.5, 1.5).expect("clamped");
        assert_eq!(clamped, EdgePortalSlot::full(Edge::Top));
        let thirds = EdgePortalSlot::split_even(Edge::Right, 3);
        assert_eq!(thirds.len(), 3);
        assert_eq!(thirds[0].start_ratio, 0.0);
        assert_eq!(thirds[2].end_ratio, 1.0);
        assert!(!thirds[0].overlaps(&thirds[1]));
        assert!(!thirds[1].overlaps(&thirds[2]));

        let new_msgs: [(u8, ControlMessage); 8] = [
            (
                62,
                ControlMessage::WakeDisplay(Box::new(WakeDisplay {
                    request_id: 101,
                    reason: Some("slide_in".to_owned()),
                })),
            ),
            (
                63,
                ControlMessage::WakeDisplayResult(Box::new(WakeDisplayResult {
                    request_id: 101,
                    awake: true,
                    screen_locked: true,
                    error: None,
                })),
            ),
            (
                64,
                ControlMessage::DisplayProfileRequest(Box::new(DisplayProfileRequest::adapt(
                    202, 0, 2560, 1440, 2.0,
                ))),
            ),
            (
                65,
                ControlMessage::DisplayProfileAck(Box::new(DisplayProfileAck {
                    request_id: 202,
                    display_index: 0,
                    applied: true,
                    restored: false,
                    actual_width: 2560,
                    actual_height: 1440,
                    actual_scale_factor: 2.0,
                    error: None,
                })),
            ),
            (
                66,
                ControlMessage::PrivacyCurtainRequest(PrivacyCurtainConfig {
                    mask_display: true,
                    lock_on_disconnect: true,
                }),
            ),
            (
                67,
                ControlMessage::PrivacyCurtainState(Box::new(PrivacyCurtainState {
                    curtain_active: true,
                    lock_on_disconnect_armed: true,
                    locally_dismissed: false,
                    supported: true,
                    error: None,
                })),
            ),
            (
                68,
                ControlMessage::PortalLayoutSync(Box::new(PortalLayoutSync {
                    updated_at_ms: 99_999,
                    slots: vec![
                        (DeviceId::new("mac"), DeviceId::new("win"), slot_top),
                        (DeviceId::new("mac"), DeviceId::new("mini"), slot_bottom),
                    ],
                })),
            ),
            (
                69,
                ControlMessage::MouseButtonAt {
                    button: MouseButton::Left,
                    state: ButtonState::Down,
                    x_px: 912.5,
                    y_px: 484.0,
                    generation: 42,
                },
            ),
        ];

        for (expected_tag, msg) in new_msgs {
            let bytes = encode_frame(&msg).expect("encode workspace msg");
            assert_eq!(
                bytes[0], expected_tag,
                "append-only discriminant shifted for {msg:?}"
            );
            let decoded: ControlMessage = decode_frame(&bytes).expect("decode workspace msg");
            assert_eq!(decoded, msg);
        }

        // Verify hot-path wire sizes & DatagramFrame struct size stay strictly within M0 budget.
        assert!(std::mem::size_of::<DatagramFrame>() <= 16);
        assert!(
            encode_frame(&DatagramFrame::PointerDelta {
                seq: 1_000_000,
                dx: 12.5,
                dy: -8.25,
            })
            .unwrap()
            .len()
                <= 16
        );
        assert!(
            encode_frame(&DatagramFrame::Scroll {
                seq: 1_000_000,
                dx: 0.0,
                dy: -120.0,
            })
            .unwrap()
            .len()
                <= 16
        );
        assert!(
            encode_frame(&ControlMessage::Key {
                code: KeyCode::ControlLeft,
                state: KeyState::Down,
            })
            .unwrap()
            .len()
                <= 6
        );
        assert!(
            encode_frame(&ControlMessage::MouseButton {
                button: MouseButton::Left,
                state: ButtonState::Down,
            })
            .unwrap()
            .len()
                <= 6
        );
        assert!(
            encode_frame(&ControlMessage::Heartbeat {
                sent_at_ms: 1_765_000_000_000,
            })
            .unwrap()
            .len()
                <= 10
        );
        assert!(
            encode_frame(&ControlMessage::ClipboardOffer(PayloadOffer {
                id: PayloadId(42),
                source: DeviceId::new("win-workstation"),
                generation: 12,
                kind: PayloadKind::Clipboard {
                    mime_types: vec![
                        "image/png".to_owned(),
                        "text/plain".to_owned(),
                        "text/html".to_owned(),
                    ],
                },
                total_bytes: 25 * 1024 * 1024,
                lazy: true,
            }))
            .unwrap()
            .len()
                <= 96
        );
        assert!(
            encode_frame(&ControlMessage::PrivacyCurtainRequest(
                PrivacyCurtainConfig {
                    mask_display: true,
                    lock_on_disconnect: false,
                }
            ))
            .unwrap()
            .len()
                <= 4
        );

        // Verify #[serde(default)] backward compatibility when self-describing decoders omit fields.
        assert_eq!(decode_empty_map::<WakeDisplay>(), WakeDisplay::default());
        assert_eq!(
            decode_empty_map::<WakeDisplayResult>(),
            WakeDisplayResult::default()
        );
        assert_eq!(
            decode_empty_map::<DisplayProfileRequest>(),
            DisplayProfileRequest::default()
        );
        assert_eq!(
            decode_empty_map::<DisplayProfileAck>(),
            DisplayProfileAck::default()
        );
        assert_eq!(
            decode_empty_map::<PrivacyCurtainConfig>(),
            PrivacyCurtainConfig::default()
        );
        assert_eq!(
            decode_empty_map::<PrivacyCurtainState>(),
            PrivacyCurtainState::default()
        );
        assert_eq!(
            decode_empty_map::<EdgePortalSlot>(),
            EdgePortalSlot::default()
        );
        assert_eq!(
            decode_empty_map::<PortalLayoutSync>(),
            PortalLayoutSync::default()
        );
        let req = DisplayProfileRequest::adapt(1, 0, 1920, 1080, 1.5);
        assert!(req.is_valid());
        assert!(DisplayProfileRequest::restore(2, 0).is_valid());
        assert!(!DisplayProfileRequest::adapt(3, 0, 0, 1080, 1.0).is_valid());
    }

    #[test]
    fn device_notification_variants_append_only_and_roundtrip() {
        // Base discriminant for the append-only notification pair on HEAD (directly after
        // `FileDrag` = 70).
        const NOTIFY_BASE_TAG: u8 = 71;

        let notif = DeviceNotification {
            notification_id: "wechat-42".to_owned(),
            app_id: "com.tencent.xin".to_owned(),
            app_name: "微信".to_owned(),
            unread_count: Some(3),
            summary: Some("3 条新消息".to_owned()),
            kind: NotificationKind::AppBadge,
            timestamp_ms: 1_765_000_000_123,
        };
        assert!(notif.is_valid());

        let dismiss = DeviceNotificationDismiss {
            notification_id: Some("wechat-42".to_owned()),
            app_id: Some("com.tencent.xin".to_owned()),
            timestamp_ms: 1_765_000_000_999,
        };
        assert!(dismiss.is_valid());

        let msgs: [(u8, ControlMessage); 2] = [
            (
                NOTIFY_BASE_TAG,
                ControlMessage::DeviceNotification(Box::new(notif)),
            ),
            (
                NOTIFY_BASE_TAG + 1,
                ControlMessage::DeviceNotificationDismiss(Box::new(dismiss)),
            ),
        ];

        for (expected_tag, msg) in msgs {
            let bytes = encode_frame(&msg).expect("encode notification msg");
            assert_eq!(
                bytes[0], expected_tag,
                "append-only discriminant shifted for {msg:?}"
            );
            let decoded: ControlMessage = decode_frame(&bytes).expect("decode notification msg");
            assert_eq!(decoded, msg);
        }

        // Verify #[serde(default)] backward compatibility for JSON decoders omitting fields.
        assert_eq!(
            decode_empty_map::<DeviceNotification>(),
            DeviceNotification::default()
        );
        assert_eq!(
            decode_empty_map::<DeviceNotificationDismiss>(),
            DeviceNotificationDismiss::default()
        );
    }

    #[test]
    fn mobile_remote_append_only_variants_and_wol_helpers_roundtrip() {
        const MOBILE_REMOTE_BASE_TAG: u8 = 73;

        let wol_req = WakeOnLanRequest {
            request_id: 9,
            target_fingerprint: "abcd1234".to_owned(),
            target_device_id: Some(DeviceId::new("studio-mac")),
            mac_address: [0x02, 0x11, 0x22, 0x33, 0x44, 0x55],
            broadcast_ipv4: Some([192, 168, 1, 255]),
        };
        let wol_res = WakeOnLanResult {
            request_id: 9,
            sent: true,
            proxy_device_id: Some(DeviceId::new("mini-proxy")),
            error: None,
        };
        let msgs: [(u8, ControlMessage); 4] = [
            (
                MOBILE_REMOTE_BASE_TAG,
                ControlMessage::InputText {
                    generation: 42,
                    text: "你好 Unbezel 🚀".to_owned(),
                },
            ),
            (
                MOBILE_REMOTE_BASE_TAG + 1,
                ControlMessage::InputFeedback {
                    code: RemoteInputErrorCode::SasElevationRequired,
                    message: "请开启 Windows 提权输入助手".to_owned(),
                },
            ),
            (
                MOBILE_REMOTE_BASE_TAG + 2,
                ControlMessage::WakeOnLanRequest(Box::new(wol_req)),
            ),
            (
                MOBILE_REMOTE_BASE_TAG + 3,
                ControlMessage::WakeOnLanResult(Box::new(wol_res)),
            ),
        ];
        for (expected_tag, msg) in msgs {
            let bytes = encode_frame(&msg).expect("encode mobile remote msg");
            assert_eq!(
                bytes[0], expected_tag,
                "append-only discriminant shifted for {msg:?}"
            );
            let decoded: ControlMessage = decode_frame(&bytes).expect("decode mobile remote msg");
            assert_eq!(decoded, msg);
        }

        // Verify MAC validation and 102-byte magic packet framing.
        assert!(!is_valid_wol_mac([0, 0, 0, 0, 0, 0]));
        assert!(!is_valid_wol_mac([0xff; 6]));
        assert!(!is_valid_wol_mac([0x01, 0x00, 0x5e, 0x00, 0x00, 0x01]));
        let mac = parse_mac_address("02:11:22:33:44:55").expect("valid mac");
        assert!(is_valid_wol_mac(mac));
        assert_eq!(format_mac_address(mac), "02:11:22:33:44:55");
        let pkt = build_wol_magic_packet(mac);
        assert_eq!(&pkt[..6], &[0xff; 6]);
        for i in 0..16 {
            assert_eq!(&pkt[6 + i * 6..6 + (i + 1) * 6], &mac);
        }

        // Verify TLV roundtrips.
        let displays = RemoteDisplayInfo::from_display_and_monitors(
            &DisplaySpec {
                pixel_width: 2560,
                pixel_height: 1440,
                physical_width_mm: 597.0,
                physical_height_mm: 336.0,
                scale_factor: 2.0,
            },
            &[
                MonitorRect {
                    x: 0,
                    y: 0,
                    width: 2560,
                    height: 1440,
                },
                MonitorRect {
                    x: 2560,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ],
        );
        let disp_tlv = encode_display_metadata_tlv(&displays).expect("encode display tlv");
        assert_eq!(decode_display_metadata_tlv(&disp_tlv).unwrap(), displays);

        let mac_tlv = encode_wol_macs_tlv(&[[0; 6], mac, mac, [0xff; 6]]).expect("encode mac tlv");
        assert_eq!(decode_wol_macs_tlv(&mac_tlv).unwrap(), vec![mac]);

        // Verify NotificationKind snake_case JSON roundtrip.
        for kind in [
            NotificationKind::AppAlert,
            NotificationKind::AppBadge,
            NotificationKind::TaskEvent,
        ] {
            let json = serde_json::to_string(&kind).expect("serialize kind");
            let parsed: NotificationKind = serde_json::from_str(&json).expect("deserialize kind");
            assert_eq!(parsed, kind);
            assert_eq!(NotificationKind::parse(kind.as_str()), Some(kind));
        }
    }
}
