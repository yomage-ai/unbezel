//! Versioned wire-format golden corpus for `unbezel-proto` (`postcard` binary encoding).
//!
//! Because `postcard` is positional and non-self-describing, adding, reordering, or changing field
//! types on existing structs or shifting enum discriminants silently breaks cross-version peers
//! even when roundtrip tests pass. This suite pins exact hex-encoded wire frames from `v0.3.0` so
//! any accidental breaking wire change fails `cargo test --workspace` immediately.

use std::{
    collections::BTreeMap,
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};
use unbezel_proto::{
    AgentAction, AgentKeyboardAction, AgentPointerAction, AgentUiAction, ButtonState,
    CapabilityKind, CapabilityStatus, CircleInviteOffer, CircleInviteReply, CirclePreset,
    CommandOutcome, ControlLeaseInfo, ControlMessage, DatagramFrame, DenialReason,
    DeviceCapabilities, DeviceCapabilityReport, DeviceGlobalAction, DeviceId, DeviceInfo,
    DeviceRole, DeviceUpdateStatus, DisplayProfileAck, DisplayProfileRequest, DisplaySpec, Edge,
    EdgePortalSlot, FileEntry, FileOpResponse, FileReadRequest, FileWritePrepareRequest,
    ImageFormat, InlineClipboard, KeyCode, KeyState, MODIFIER_META_LEFT, MODIFIER_SHIFT_LEFT,
    MonitorRect, MouseButton, OverwritePolicy, PROTOCOL_VERSION, PayloadId, PayloadKind,
    PayloadOffer, PermissionPolicy, Platform, PortalLayoutSync, PrivacyCurtainConfig,
    PrivacyCurtainState, RemoteCommandRequest, RemoteCommandResult, ScreenCaptureRequest,
    ScreenRegion, SharedTableItem, SharedTableKind, ShelfItem, StreamKind, StreamRoute,
    UiScrollDirection, UiTreeRequest, UpdateStage, UpdateTriggerRequest, WakeDisplay,
    WakeDisplayResult, WanP2pSignal, decode_frame, encode_frame,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct GoldenCorpus {
    protocol_version: u16,
    release: String,
    entries: BTreeMap<String, String>,
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn from_hex(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len() % 2, 0, "hex string must have even length");
    let bytes = hex.as_bytes();
    let (chunks, remainder) = bytes.as_chunks::<2>();
    assert!(remainder.is_empty(), "hex string must have even length");
    let mut out = Vec::with_capacity(chunks.len());
    for pair in chunks {
        let s = std::str::from_utf8(pair).expect("valid ascii hex");
        out.push(u8::from_str_radix(s, 16).expect("valid hex byte"));
    }
    out
}

fn sample_device() -> DeviceInfo {
    DeviceInfo::new(
        DeviceId::new("mac-studio"),
        "Mac Studio",
        Platform::MacOs,
        DeviceRole::Control,
        DisplaySpec {
            pixel_width: 3840,
            pixel_height: 2160,
            physical_width_mm: 597.0,
            physical_height_mm: 336.0,
            scale_factor: 2.0,
        },
        DeviceCapabilities::desktop_full(),
    )
}

fn datagram_vectors() -> Vec<(&'static str, DatagramFrame)> {
    vec![
        (
            "datagram.pointer_delta",
            DatagramFrame::PointerDelta {
                seq: 42,
                dx: 12.5,
                dy: -3.25,
            },
        ),
        (
            "datagram.pointer_warp",
            DatagramFrame::PointerWarp {
                seq: 77,
                x_px: 1920.0,
                y_px: 1080.0,
            },
        ),
        (
            "datagram.scroll",
            DatagramFrame::Scroll {
                seq: 88,
                dx: -1.5,
                dy: 24.0,
            },
        ),
        (
            "datagram.ping",
            DatagramFrame::Ping {
                seq: 99,
                sent_at_us: 1_234_567,
            },
        ),
        (
            "datagram.pong",
            DatagramFrame::Pong {
                seq: 99,
                sent_at_us: 1_234_567,
            },
        ),
    ]
}

fn agent_action_vectors() -> Vec<(&'static str, AgentAction)> {
    vec![
        (
            "agent.pointer_click",
            AgentAction::Pointer(AgentPointerAction::Click {
                x_px: 640.0,
                y_px: 360.0,
                button: MouseButton::Left,
                count: 2,
            }),
        ),
        (
            "agent.keyboard_hotkey",
            AgentAction::Keyboard(AgentKeyboardAction::Hotkey {
                modifiers: vec![KeyCode::MetaLeft, KeyCode::ShiftLeft],
                key: KeyCode::KeyC,
            }),
        ),
        (
            "agent.ui_click_node",
            AgentAction::UiAction(AgentUiAction::ClickNode {
                view_id: Some("com.example:id/ok".to_owned()),
                text: Some("OK".to_owned()),
                content_desc: None,
                index: 0,
            }),
        ),
        (
            "agent.ui_scroll_global",
            AgentAction::UiAction(AgentUiAction::ScrollNode {
                view_id: None,
                text: Some("List".to_owned()),
                content_desc: None,
                direction: UiScrollDirection::Forward,
                index: 1,
            }),
        ),
        (
            "agent.ui_global_action",
            AgentAction::UiAction(AgentUiAction::GlobalAction {
                action: DeviceGlobalAction::WakeScreen,
            }),
        ),
    ]
}

#[allow(clippy::too_many_lines)]
fn control_vectors() -> Vec<(&'static str, ControlMessage)> {
    let dev = sample_device();
    let offer = PayloadOffer {
        id: PayloadId(42),
        source: DeviceId::new("mac-studio"),
        generation: 7,
        kind: PayloadKind::Clipboard {
            mime_types: vec!["text/plain".to_owned(), "image/png".to_owned()],
        },
        total_bytes: 16_384,
        lazy: true,
    };
    let table_item = SharedTableItem {
        id: PayloadId(99),
        circle_id: "CR-1122-3344".to_owned(),
        source: DeviceId::new("mac-studio"),
        source_fingerprint: "aa11-bb22-cc33".to_owned(),
        owner_label: "Owner".to_owned(),
        note: Some("design".to_owned()),
        kind: SharedTableKind::Files {
            entries: vec![FileEntry {
                relative_path: "docs/spec.pdf".to_owned(),
                size_bytes: 4096,
                is_dir: false,
            }],
        },
        total_bytes: 4096,
        created_at_ms: 1_700_000_000_000,
        expires_at_ms: Some(1_700_086_400_000),
    };
    let slot = EdgePortalSlot::new(Edge::Right, 0.0, 0.5).expect("valid slot");

    vec![
        (
            "control.00_hello",
            ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                device: dev.clone(),
            },
        ),
        (
            "control.01_heartbeat",
            ControlMessage::Heartbeat {
                sent_at_ms: 1_700_000_000_123,
            },
        ),
        (
            "control.02_heartbeat_ack",
            ControlMessage::HeartbeatAck {
                sent_at_ms: 1_700_000_000_123,
            },
        ),
        (
            "control.03_focus_enter",
            ControlMessage::FocusEnter {
                target: DeviceId::new("win-pc"),
                entry_x_px: 100.0,
                entry_y_px: 200.0,
                generation: 9,
            },
        ),
        (
            "control.04_focus_leave",
            ControlMessage::FocusLeave {
                target: DeviceId::new("win-pc"),
                generation: 10,
            },
        ),
        (
            "control.05_key",
            ControlMessage::Key {
                code: KeyCode::KeyA,
                state: KeyState::Down,
            },
        ),
        (
            "control.06_mouse_button",
            ControlMessage::MouseButton {
                button: MouseButton::Left,
                state: ButtonState::Down,
            },
        ),
        ("control.07_release_all", ControlMessage::ReleaseAllInputs),
        (
            "control.09_clipboard_offer",
            ControlMessage::ClipboardOffer(offer.clone()),
        ),
        (
            "control.11_shelf_park",
            ControlMessage::ShelfPark(ShelfItem {
                offer,
                parked_at_ms: 1_700_000_000_000,
                origin_edge: Edge::Right,
            }),
        ),
        (
            "control.14_stream_route",
            ControlMessage::StreamRouteUpdate(StreamRoute {
                id: 1,
                kind: StreamKind::InputControl,
                source: DeviceId::new("mac-studio"),
                target: DeviceId::new("win-pc"),
                active: true,
            }),
        ),
        (
            "control.15_agent_capture_req",
            ControlMessage::AgentCaptureRequest(Box::new(ScreenCaptureRequest {
                request_id: 5,
                region: Some(ScreenRegion {
                    x: 10,
                    y: 20,
                    width: 800,
                    height: 600,
                }),
                max_width: Some(1280),
                format: ImageFormat::Png,
            })),
        ),
        (
            "control.22_capabilities_resp",
            ControlMessage::CapabilitiesResponse {
                request_id: 11,
                report: Box::new(DeviceCapabilityReport {
                    device_id: DeviceId::new("mac-studio"),
                    platform: Platform::MacOs,
                    fingerprint: "1111-2222-3333".to_owned(),
                    trusted: true,
                    identity_changed: false,
                    policy: PermissionPolicy::default(),
                    capabilities: vec![CapabilityStatus {
                        capability: CapabilityKind::CommandExec,
                        available: false,
                        reason: Some(DenialReason::UserDenied),
                        detail: Some("disabled".to_owned()),
                    }],
                }),
            },
        ),
        (
            "control.23_remote_cmd_exec",
            ControlMessage::RemoteCommandExec(Box::new(RemoteCommandRequest {
                request_id: 12,
                command: "hostname".to_owned(),
                args: Vec::new(),
                cwd: None,
                timeout_ms: 5_000,
                use_shell: false,
            })),
        ),
        (
            "control.26_remote_cmd_done",
            ControlMessage::RemoteCommandDone(Box::new(RemoteCommandResult {
                request_id: 12,
                target_device: "mac-studio".to_owned(),
                transport: "quic".to_owned(),
                execution_account: "user".to_owned(),
                outcome: CommandOutcome::Completed,
                exit_code: Some(0),
                stdout: "mac-studio\n".to_owned(),
                stderr: String::new(),
                duration_ms: 14,
                denial_reason: None,
                error: None,
            })),
        ),
        (
            "control.27_file_write_prepare",
            ControlMessage::FileWritePrepare(Box::new(FileWritePrepareRequest {
                request_id: 13,
                path: "/tmp/out.txt".to_owned(),
                overwrite: OverwritePolicy::Overwrite,
                total_bytes: 128,
            })),
        ),
        (
            "control.28_file_read_req",
            ControlMessage::FileReadReq(Box::new(FileReadRequest {
                request_id: 14,
                path: "/tmp/in.txt".to_owned(),
            })),
        ),
        (
            "control.29_file_op_resp",
            ControlMessage::FileOpResp(Box::new(FileOpResponse {
                request_id: 13,
                ok: true,
                path: "/tmp/out.txt".to_owned(),
                bytes_len: 128,
                blake3_hex: Some("deadbeef".to_owned()),
                denial_reason: None,
                error: None,
            })),
        ),
        (
            "control.30_modifier_sync",
            ControlMessage::ModifierSync {
                mask: MODIFIER_SHIFT_LEFT | MODIFIER_META_LEFT,
            },
        ),
        (
            "control.31_display_metrics",
            ControlMessage::DisplayMetricsUpdated(dev.display),
        ),
        (
            "control.33_control_lease",
            ControlMessage::ControlLeaseChanged(ControlLeaseInfo {
                holder: Some(DeviceId::new("mac-studio")),
                holder_label: Some("Mac".to_owned()),
                acquired_at_ms: 1_700_000_000_000,
            }),
        ),
        (
            "control.36_table_item_published",
            ControlMessage::TableItemPublished(Box::new(table_item)),
        ),
        (
            "control.39_app_update_status",
            ControlMessage::AppUpdateStatus(Box::new(DeviceUpdateStatus {
                device: DeviceId::new("mac-studio"),
                platform: Platform::MacOs,
                target_arch: "darwin-aarch64".to_owned(),
                current_version: "0.3.0".to_owned(),
                available_version: Some("0.3.1".to_owned()),
                release_notes: None,
                stage: UpdateStage::Idle,
                downloaded_bytes: 0,
                total_bytes: 0,
                message: None,
                self_update_supported: true,
                updated_at_ms: 1_700_000_000_000,
            })),
        ),
        (
            "control.41_app_update_trigger",
            ControlMessage::AppUpdateTrigger(Box::new(UpdateTriggerRequest {
                request_id: 3,
                target_version: Some("0.3.1".to_owned()),
                channel: "stable".to_owned(),
                manifest_url: None,
                check_only: true,
            })),
        ),
        (
            "control.42_circle_invite_offer",
            ControlMessage::CircleInviteOffer(Box::new(CircleInviteOffer {
                invite_id: 1,
                circle_id: "CR-HOME".to_owned(),
                name: "Home".to_owned(),
                preset: CirclePreset::Home,
                inviter_owner: "Owner".to_owned(),
                expires_at_ms: None,
            })),
        ),
        (
            "control.43_circle_invite_reply",
            ControlMessage::CircleInviteReply(CircleInviteReply {
                invite_id: 1,
                circle_id: "CR-HOME".to_owned(),
                accepted: true,
                as_shared_device: false,
            }),
        ),
        (
            "control.50_clipboard_inline",
            ControlMessage::ClipboardInline(Box::new(InlineClipboard {
                id: PayloadId(50),
                source: DeviceId::new("ios-phone"),
                generation: 1,
                text: "839201".to_owned(),
                sensitive: true,
                label: Some("Bank".to_owned()),
            })),
        ),
        ("control.51_screen_active", ControlMessage::ScreenActive(true)),
        (
            "control.52_desktop_monitors",
            ControlMessage::DesktopMonitors(
                dev.display,
                vec![MonitorRect {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                }],
            ),
        ),
        (
            "control.53_stream_offer",
            ControlMessage::StreamOffer {
                session_id: 0x0102_0304_0506_0708,
                udp_port: 54_800,
                offer_bytes: vec![1, 2, 3, 4],
            },
        ),
        (
            "control.54_stream_accept",
            ControlMessage::StreamAccept {
                session_id: 0x0102_0304_0506_0708,
                udp_port: 54_801,
                accept_bytes: vec![9, 8, 7],
            },
        ),
        (
            "control.55_stream_stop",
            ControlMessage::StreamStop {
                session_id: 0x0102_0304_0506_0708,
                reason: Some("closed".to_owned()),
            },
        ),
        (
            "control.56_stream_rejected",
            ControlMessage::StreamRejected {
                session_id: 0x0102_0304_0506_0708,
                reason: "denied".to_owned(),
            },
        ),
        (
            "control.57_ui_tree_req",
            ControlMessage::UiTreeRequest(Box::new(UiTreeRequest {
                request_id: 21,
                max_depth: Some(8),
                include_invisible: false,
            })),
        ),
        (
            "control.61_wan_p2p_offer",
            ControlMessage::WanP2pSignal(Box::new(WanP2pSignal::Offer {
                attempt_id: 42,
                stun_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)), 44_782),
                candidates: vec![SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)),
                    51_234,
                )],
                punch_token: [0xA5; 16],
            })),
        ),
        (
            "control.62_wake_display",
            ControlMessage::WakeDisplay(Box::new(WakeDisplay {
                request_id: 31,
                reason: Some("slide_in".to_owned()),
            })),
        ),
        (
            "control.63_wake_display_result",
            ControlMessage::WakeDisplayResult(Box::new(WakeDisplayResult {
                request_id: 31,
                awake: true,
                screen_locked: false,
                error: None,
            })),
        ),
        (
            "control.64_display_profile_req",
            ControlMessage::DisplayProfileRequest(Box::new(DisplayProfileRequest::adapt(
                32, 0, 2560, 1440, 2.0,
            ))),
        ),
        (
            "control.65_display_profile_ack",
            ControlMessage::DisplayProfileAck(Box::new(DisplayProfileAck {
                request_id: 32,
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
            "control.66_privacy_curtain_req",
            ControlMessage::PrivacyCurtainRequest(PrivacyCurtainConfig {
                mask_display: true,
                lock_on_disconnect: true,
            }),
        ),
        (
            "control.67_privacy_curtain_state",
            ControlMessage::PrivacyCurtainState(Box::new(PrivacyCurtainState {
                curtain_active: true,
                lock_on_disconnect_armed: true,
                locally_dismissed: false,
                supported: true,
                error: None,
            })),
        ),
        (
            "control.68_portal_layout_sync",
            ControlMessage::PortalLayoutSync(Box::new(PortalLayoutSync {
                updated_at_ms: 1_700_000_000_000,
                slots: vec![(DeviceId::new("mac-studio"), DeviceId::new("win-pc"), slot)],
            })),
        ),
    ]
}

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/wire_v0_3_0.json")
}

#[test]
fn wire_v0_3_0_golden_corpus_decodes_and_matches_byte_for_byte() {
    let datagrams = datagram_vectors();
    let actions = agent_action_vectors();
    let controls = control_vectors();

    let mut generated = BTreeMap::new();
    for (name, frame) in &datagrams {
        let bytes = encode_frame(frame).expect("encode datagram");
        generated.insert((*name).to_owned(), to_hex(&bytes));
    }
    for (name, action) in &actions {
        let bytes = encode_frame(action).expect("encode agent action");
        generated.insert((*name).to_owned(), to_hex(&bytes));
    }
    for (name, msg) in &controls {
        let bytes = encode_frame(msg).expect("encode control message");
        generated.insert((*name).to_owned(), to_hex(&bytes));
    }

    let path = fixture_path();
    if std::env::var_os("UNBEZEL_UPDATE_WIRE_GOLDEN").is_some() {
        fs::create_dir_all(path.parent().expect("fixture dir")).expect("create fixture dir");
        let corpus = GoldenCorpus {
            protocol_version: PROTOCOL_VERSION,
            release: "0.3.0".to_owned(),
            entries: generated.clone(),
        };
        let raw = serde_json::to_string_pretty(&corpus).expect("serialize corpus");
        fs::write(&path, format!("{raw}\n")).expect("write golden corpus");
    }

    let raw = fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "missing wire golden fixture at {} ({e}); generate with UNBEZEL_UPDATE_WIRE_GOLDEN=1",
            path.display()
        )
    });
    let golden: GoldenCorpus = serde_json::from_str(&raw).expect("parse wire_v0_3_0.json");
    assert_eq!(golden.protocol_version, PROTOCOL_VERSION);
    assert_eq!(golden.entries.len(), generated.len());

    // Decode historical golden bytes into current Rust types AND verify byte-for-byte re-encoding.
    for (name, expected) in &datagrams {
        let hex = golden
            .entries
            .get(*name)
            .unwrap_or_else(|| panic!("missing golden entry `{name}`"));
        let bytes = from_hex(hex);
        let decoded: DatagramFrame = decode_frame(&bytes)
            .unwrap_or_else(|e| panic!("failed to decode golden `{name}`: {e}"));
        assert_eq!(&decoded, expected, "golden decode mismatch for `{name}`");
        assert_eq!(
            generated[*name], *hex,
            "wire encoding drift detected for `{name}` (would break v0.3.0 peers!)"
        );
    }

    for (name, expected) in &actions {
        let hex = golden
            .entries
            .get(*name)
            .unwrap_or_else(|| panic!("missing golden entry `{name}`"));
        let bytes = from_hex(hex);
        let decoded: AgentAction = decode_frame(&bytes)
            .unwrap_or_else(|e| panic!("failed to decode golden `{name}`: {e}"));
        assert_eq!(&decoded, expected, "golden decode mismatch for `{name}`");
        assert_eq!(
            generated[*name], *hex,
            "wire encoding drift detected for `{name}` (would break v0.3.0 peers!)"
        );
    }

    for (name, expected) in &controls {
        let hex = golden
            .entries
            .get(*name)
            .unwrap_or_else(|| panic!("missing golden entry `{name}`"));
        let bytes = from_hex(hex);
        let decoded: ControlMessage = decode_frame(&bytes)
            .unwrap_or_else(|e| panic!("failed to decode golden `{name}`: {e}"));
        assert_eq!(&decoded, expected, "golden decode mismatch for `{name}`");
        assert_eq!(
            generated[*name], *hex,
            "wire encoding drift detected for `{name}` (would break v0.3.0 peers!)"
        );
    }
}
