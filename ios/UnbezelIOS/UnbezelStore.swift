import Foundation
import PhotosUI
import SwiftUI
import UIKit
import UniformTypeIdentifiers

// MARK: - Authoritative Rust MobileUiSnapshot Mirror (crates/unbezel-mobile)

struct MobileUiSnapshot: Decodable, Equatable {
    var engineId: UInt64 = 0
    var snapshotVersion: UInt64 = 0
    var fingerprint: String = ""
    var notificationText: String = "共 1 台，1 台在线"
    var personal = PersonalUiSnapshot()
    var nearbyPeers: [NearbyPeerUi] = []
    var clipboard = ClipboardUiSnapshot()
    var files = FilesUiSnapshot()
    var remote = RemoteUiSnapshot()
    var table = CoffeeTableUiSnapshot()
    var relay = RelayUiSnapshot()
    var workspaceSwitcher: [WorkspaceSwitcherItemUi] = []
    var awayDesktopNotificationsEnabled: Bool = false

    enum CodingKeys: String, CodingKey {
        case engineId = "engine_id"
        case snapshotVersion = "snapshot_version"
        case fingerprint
        case notificationText = "notification_text"
        case personal
        case nearbyPeers = "nearby_peers"
        case clipboard, files, remote, table, relay
        case workspaceSwitcher = "workspace_switcher"
        case awayDesktopNotificationsEnabled = "away_desktop_notifications_enabled"
    }

    init() {}

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        engineId = try c.decodeIfPresent(UInt64.self, forKey: .engineId) ?? 0
        snapshotVersion = try c.decodeIfPresent(UInt64.self, forKey: .snapshotVersion) ?? 0
        fingerprint = try c.decodeIfPresent(String.self, forKey: .fingerprint) ?? ""
        notificationText = try c.decodeIfPresent(String.self, forKey: .notificationText) ?? "共 1 台，1 台在线"
        personal = try c.decodeIfPresent(PersonalUiSnapshot.self, forKey: .personal) ?? PersonalUiSnapshot()
        nearbyPeers = try c.decodeIfPresent([NearbyPeerUi].self, forKey: .nearbyPeers) ?? []
        clipboard = try c.decodeIfPresent(ClipboardUiSnapshot.self, forKey: .clipboard) ?? ClipboardUiSnapshot()
        files = try c.decodeIfPresent(FilesUiSnapshot.self, forKey: .files) ?? FilesUiSnapshot()
        remote = try c.decodeIfPresent(RemoteUiSnapshot.self, forKey: .remote) ?? RemoteUiSnapshot()
        table = try c.decodeIfPresent(CoffeeTableUiSnapshot.self, forKey: .table) ?? CoffeeTableUiSnapshot()
        relay = try c.decodeIfPresent(RelayUiSnapshot.self, forKey: .relay) ?? RelayUiSnapshot()
        workspaceSwitcher = try c.decodeIfPresent([WorkspaceSwitcherItemUi].self, forKey: .workspaceSwitcher) ?? []
        awayDesktopNotificationsEnabled =
            try c.decodeIfPresent(Bool.self, forKey: .awayDesktopNotificationsEnabled) ?? false
    }
}

struct RelayProbeUi: Decodable, Equatable {
    var tlsOk: Bool = false
    var authOk: Bool = false
    var udpOk: Bool = false
    var tlsRttMs: Double?
    var udpRttMs: Double?
    var error: String?

    enum CodingKeys: String, CodingKey {
        case tlsOk = "tls_ok"
        case authOk = "auth_ok"
        case udpOk = "udp_ok"
        case tlsRttMs = "tls_rtt_ms"
        case udpRttMs = "udp_rtt_ms"
        case error
    }

    init() {}

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        tlsOk = try c.decodeIfPresent(Bool.self, forKey: .tlsOk) ?? false
        authOk = try c.decodeIfPresent(Bool.self, forKey: .authOk) ?? false
        udpOk = try c.decodeIfPresent(Bool.self, forKey: .udpOk) ?? false
        tlsRttMs = try c.decodeIfPresent(Double.self, forKey: .tlsRttMs)
        udpRttMs = try c.decodeIfPresent(Double.self, forKey: .udpRttMs)
        error = try c.decodeIfPresent(String.self, forKey: .error)
    }
}

struct RelayUiSnapshot: Decodable, Equatable {
    var enabled: Bool = false
    var mode: String = "custom"
    var controlAddr: String = ""
    var tlsSha256Pin: String = ""
    var nodeName: String = ""
    var hasToken: Bool = false
    var onDemandOnly: Bool = true
    var syncClipboardOverWan: Bool = false
    var autoUpgradeLan: Bool = true
    var enableP2p: Bool = true
    var state: String = "disabled"
    var statusLabel: String = "未启用"
    var tlsRttMs: Double?
    var udpRttMs: Double?
    var error: String?
    var onlinePeerCount: Int = 0
    var probing: Bool = false
    var lastProbe: RelayProbeUi?

    enum CodingKeys: String, CodingKey {
        case enabled, mode, state, error, probing
        case controlAddr = "control_addr"
        case tlsSha256Pin = "tls_sha256_pin"
        case nodeName = "node_name"
        case hasToken = "has_token"
        case onDemandOnly = "on_demand_only"
        case syncClipboardOverWan = "sync_clipboard_over_wan"
        case autoUpgradeLan = "auto_upgrade_lan"
        case enableP2p = "enable_p2p"
        case statusLabel = "status_label"
        case tlsRttMs = "tls_rtt_ms"
        case udpRttMs = "udp_rtt_ms"
        case onlinePeerCount = "online_peer_count"
        case lastProbe = "last_probe"
    }

    init() {}

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
        mode = try c.decodeIfPresent(String.self, forKey: .mode) ?? "custom"
        controlAddr = try c.decodeIfPresent(String.self, forKey: .controlAddr) ?? ""
        tlsSha256Pin = try c.decodeIfPresent(String.self, forKey: .tlsSha256Pin) ?? ""
        nodeName = try c.decodeIfPresent(String.self, forKey: .nodeName) ?? ""
        hasToken = try c.decodeIfPresent(Bool.self, forKey: .hasToken) ?? false
        onDemandOnly = try c.decodeIfPresent(Bool.self, forKey: .onDemandOnly) ?? true
        syncClipboardOverWan = try c.decodeIfPresent(Bool.self, forKey: .syncClipboardOverWan) ?? false
        autoUpgradeLan = try c.decodeIfPresent(Bool.self, forKey: .autoUpgradeLan) ?? true
        enableP2p = try c.decodeIfPresent(Bool.self, forKey: .enableP2p) ?? true
        state = try c.decodeIfPresent(String.self, forKey: .state) ?? "disabled"
        statusLabel = try c.decodeIfPresent(String.self, forKey: .statusLabel) ?? "未启用"
        tlsRttMs = try c.decodeIfPresent(Double.self, forKey: .tlsRttMs)
        udpRttMs = try c.decodeIfPresent(Double.self, forKey: .udpRttMs)
        error = try c.decodeIfPresent(String.self, forKey: .error)
        onlinePeerCount = try c.decodeIfPresent(Int.self, forKey: .onlinePeerCount) ?? 0
        probing = try c.decodeIfPresent(Bool.self, forKey: .probing) ?? false
        lastProbe = try c.decodeIfPresent(RelayProbeUi.self, forKey: .lastProbe)
    }
}

struct WorkspaceSwitcherItemUi: Decodable, Identifiable, Equatable {
    let fingerprint: String
    let route: String?
    let targetKey: String
    let displayName: String
    let platformKind: String
    let statusText: String
    let connectionPathLabel: String
    let online: Bool
    let wanReachable: Bool
    let screenOff: Bool
    let input: Bool
    let active: Bool

    var id: String { fingerprint }

    enum CodingKeys: String, CodingKey {
        case fingerprint, route, online, input, active
        case targetKey = "target_key"
        case displayName = "display_name"
        case platformKind = "platform_kind"
        case statusText = "status_text"
        case connectionPathLabel = "connection_path_label"
        case wanReachable = "wan_reachable"
        case screenOff = "screen_off"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        fingerprint = try c.decode(String.self, forKey: .fingerprint)
        route = try c.decodeIfPresent(String.self, forKey: .route)
        targetKey = try c.decode(String.self, forKey: .targetKey)
        displayName = try c.decode(String.self, forKey: .displayName)
        platformKind = try c.decode(String.self, forKey: .platformKind)
        statusText = try c.decode(String.self, forKey: .statusText)
        connectionPathLabel = try c.decodeIfPresent(String.self, forKey: .connectionPathLabel) ?? ""
        online = try c.decode(Bool.self, forKey: .online)
        wanReachable = try c.decodeIfPresent(Bool.self, forKey: .wanReachable) ?? false
        screenOff = try c.decodeIfPresent(Bool.self, forKey: .screenOff) ?? false
        input = try c.decode(Bool.self, forKey: .input)
        active = try c.decode(Bool.self, forKey: .active)
    }
}

struct PersonalUiSnapshot: Decodable, Equatable {
    var joined: Bool = false
    var blocked: Bool = false
    var pairing: Bool = false
    var remaining: Int = 0
    var deviceCountText: String = "共 1 台，1 台在线"
    var canShare: Bool = false
    var pending: PendingInvitationUi?
    var updates: UpdatePlanUi?
    var members: [PersonalMemberUi] = []
    var onlineTargets: [TargetOptionUi] = []
    var message: String = ""
    var removeMemberWarning: String = "所有个人设备都将停止与它同步，已接收的本地文件会保留。离线设备会在重连后收到变更，再次加入需要重新配对。"
    var leaveSpaceWarning: String = "本机将停止同步，已接收的本地文件会保留。其他设备仍可互联，重新加入需要配对。"

    enum CodingKeys: String, CodingKey {
        case joined, blocked, pairing, remaining
        case deviceCountText = "device_count_text"
        case canShare = "can_share"
        case pending, updates, members
        case onlineTargets = "online_targets"
        case message
        case removeMemberWarning = "remove_member_warning"
        case leaveSpaceWarning = "leave_space_warning"
    }
}

struct PendingInvitationUi: Decodable, Equatable {
    let token: UInt64
    let name: String
    let code: String
}

struct UpdateTargetUi: Codable, Equatable {
    let fingerprint: String
    let admission: String
    let version: String
    let channel: String
    let generation: UInt64
    let sequence: UInt64
}

struct UpdatePlanUi: Decodable, Identifiable, Equatable {
    let summary: String
    let details: String
    let targets: [UpdateTargetUi]
    let found: Int
    let ready: Int

    var id: String { details }
}

struct PersonalMemberUi: Decodable, Identifiable, Equatable {
    let fingerprint: String
    let name: String
    let displayName: String
    let platform: String
    let platformLabel: String
    let platformKind: String
    let code: String
    let pickerLabel: String
    let statusText: String
    let paused: Bool
    let input: Bool
    let online: Bool
    let route: String?
    let peerId: String?
    let connectionPath: String
    let connectionPathLabel: String
    let rttMs: Double?
    let wanReachable: Bool
    let wanConnecting: Bool
    let wanError: String?
    let reachable: Bool
    let screenOff: Bool
    let monitorCount: Int
    let streaming: Bool
    let viewActionLabel: String
    let routeToken: UInt64
    let screenLocked: Bool
    let wolSupported: Bool

    var id: String { fingerprint }

    enum CodingKeys: String, CodingKey {
        case fingerprint, name, platform, code, paused, input, online, route, reachable, streaming
        case displayName = "display_name"
        case platformLabel = "platform_label"
        case platformKind = "platform_kind"
        case pickerLabel = "picker_label"
        case statusText = "status_text"
        case peerId = "peer_id"
        case connectionPath = "connection_path"
        case connectionPathLabel = "connection_path_label"
        case rttMs = "rtt_ms"
        case wanReachable = "wan_reachable"
        case wanConnecting = "wan_connecting"
        case wanError = "wan_error"
        case screenOff = "screen_off"
        case monitorCount = "monitor_count"
        case viewActionLabel = "view_action_label"
        case routeToken = "route_token"
        case screenLocked = "screen_locked"
        case wolSupported = "wol_supported"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        fingerprint = try c.decode(String.self, forKey: .fingerprint)
        name = try c.decode(String.self, forKey: .name)
        displayName = try c.decode(String.self, forKey: .displayName)
        platform = try c.decode(String.self, forKey: .platform)
        platformLabel = try c.decode(String.self, forKey: .platformLabel)
        platformKind = try c.decode(String.self, forKey: .platformKind)
        code = try c.decode(String.self, forKey: .code)
        pickerLabel = try c.decode(String.self, forKey: .pickerLabel)
        statusText = try c.decode(String.self, forKey: .statusText)
        paused = try c.decode(Bool.self, forKey: .paused)
        input = try c.decode(Bool.self, forKey: .input)
        online = try c.decode(Bool.self, forKey: .online)
        route = try c.decodeIfPresent(String.self, forKey: .route)
        peerId = try c.decodeIfPresent(String.self, forKey: .peerId)
        connectionPath = try c.decodeIfPresent(String.self, forKey: .connectionPath) ?? ""
        connectionPathLabel = try c.decodeIfPresent(String.self, forKey: .connectionPathLabel) ?? ""
        rttMs = try c.decodeIfPresent(Double.self, forKey: .rttMs)
        wanReachable = try c.decodeIfPresent(Bool.self, forKey: .wanReachable) ?? false
        wanConnecting = try c.decodeIfPresent(Bool.self, forKey: .wanConnecting) ?? false
        wanError = try c.decodeIfPresent(String.self, forKey: .wanError)
        reachable = try c.decodeIfPresent(Bool.self, forKey: .reachable) ?? (online || wanReachable)
        screenOff = try c.decodeIfPresent(Bool.self, forKey: .screenOff) ?? false
        monitorCount = max(1, try c.decodeIfPresent(Int.self, forKey: .monitorCount) ?? 1)
        streaming = try c.decodeIfPresent(Bool.self, forKey: .streaming) ?? false
        viewActionLabel = try c.decodeIfPresent(String.self, forKey: .viewActionLabel) ?? "进入画面"
        routeToken = try c.decodeIfPresent(UInt64.self, forKey: .routeToken) ?? 0
        screenLocked = try c.decodeIfPresent(Bool.self, forKey: .screenLocked) ?? false
        wolSupported = try c.decodeIfPresent(Bool.self, forKey: .wolSupported) ?? false
    }
}

struct TargetOptionUi: Decodable, Identifiable, Equatable {
    let route: String
    let label: String
    let input: Bool

    var id: String { route }
}

struct NearbyPeerUi: Decodable, Identifiable, Equatable {
    let id: String
    let name: String
    let displayName: String
    let platform: String
    let platformLabel: String
    let platformKind: String
    let subtitle: String
    let fingerprint: String
    let addr: String
    let canPair: Bool

    enum CodingKeys: String, CodingKey {
        case id, name, platform, subtitle, fingerprint, addr
        case displayName = "display_name"
        case platformLabel = "platform_label"
        case platformKind = "platform_kind"
        case canPair = "can_pair"
    }
}

struct ClipboardUiSnapshot: Decodable, Equatable {
    var statusText: String = "等待连接后同步"
    var lastRemoteText: String = ""
    var canShare: Bool = false
    var canPullText: Bool = false
    var token: String?

    enum CodingKeys: String, CodingKey {
        case statusText = "status_text"
        case lastRemoteText = "last_remote_text"
        case canShare = "can_share"
        case canPullText = "can_pull_text"
        case token
    }
}

struct FilesUiSnapshot: Decodable, Equatable {
    var fileTarget: String?
    var fileTargetLabel: String = "暂无在线设备"
    var canSendFile: Bool = false
    var parkedItems: [ParkedShelfUi] = []
    var receivedFiles: [ReceivedFileUi] = []

    enum CodingKeys: String, CodingKey {
        case fileTarget = "file_target"
        case fileTargetLabel = "file_target_label"
        case canSendFile = "can_send_file"
        case parkedItems = "parked_items"
        case receivedFiles = "received_files"
    }
}

struct ParkedShelfUi: Decodable, Identifiable, Equatable {
    let payloadId: UInt64
    let source: String
    let summary: String
    let totalBytes: UInt64
    let sizeText: String
    let fileCount: Int
    let receivedCount: Int
    let receiving: Bool
    let expired: Bool
    let error: String?
    let subtitle: String
    let actionLabel: String
    let canAct: Bool

    var id: UInt64 { payloadId }

    enum CodingKeys: String, CodingKey {
        case source, summary, receiving, expired, error, subtitle
        case payloadId = "payload_id"
        case totalBytes = "total_bytes"
        case sizeText = "size_text"
        case fileCount = "file_count"
        case receivedCount = "received_count"
        case actionLabel = "action_label"
        case canAct = "can_act"
    }
}

struct ReceivedFileUi: Decodable, Identifiable, Equatable {
    let name: String
    let savedPath: String
    let bytes: UInt64
    let sizeText: String
    let blake3: String
    let timeText: String

    var id: String { savedPath }
    var fileURL: URL { URL(fileURLWithPath: savedPath) }

    enum CodingKeys: String, CodingKey {
        case name, bytes, blake3
        case savedPath = "saved_path"
        case sizeText = "size_text"
        case timeText = "time_text"
    }
}

struct RemoteDisplayUi: Decodable, Identifiable, Equatable {
    let index: UInt32
    let name: String
    let width: UInt32
    let height: UInt32
    let x: Int32
    let y: Int32
    let isPrimary: Bool
    let scaleFactor: Float

    var id: UInt32 { index }

    enum CodingKeys: String, CodingKey {
        case index, name, width, height, x, y
        case isPrimary = "is_primary"
        case scaleFactor = "scale_factor"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        index = try c.decodeIfPresent(UInt32.self, forKey: .index) ?? 0
        name = try c.decodeIfPresent(String.self, forKey: .name) ?? ""
        width = try c.decodeIfPresent(UInt32.self, forKey: .width) ?? 0
        height = try c.decodeIfPresent(UInt32.self, forKey: .height) ?? 0
        x = try c.decodeIfPresent(Int32.self, forKey: .x) ?? 0
        y = try c.decodeIfPresent(Int32.self, forKey: .y) ?? 0
        isPrimary = try c.decodeIfPresent(Bool.self, forKey: .isPrimary) ?? false
        scaleFactor = try c.decodeIfPresent(Float.self, forKey: .scaleFactor) ?? 1.0
    }
}

struct RemoteStreamUiSnapshot: Decodable, Equatable {
    var active: Bool = false
    var sessionId: UInt64 = 0
    var connecting: Bool = false
    var waking: Bool = false
    var transitionLabel: String = ""
    var width: UInt32 = 0
    var height: UInt32 = 0
    var fps: Float = 0
    var rttMs: Float = 0
    var bitrateKbps: UInt32 = 0
    var transport: String = ""
    var mode: String = "hybrid"
    var codec: String = ""
    var displayIndex: UInt32 = 0
    var audioSupported: Bool = true
    var audioActive: Bool = false
    var audioMuted: Bool = true
    var adaptiveResolution: Bool = false
    var pointerMode: String = "trackpad"

    enum CodingKeys: String, CodingKey {
        case active, connecting, waking, width, height, fps, transport, mode, codec
        case sessionId = "session_id"
        case transitionLabel = "transition_label"
        case rttMs = "rtt_ms"
        case bitrateKbps = "bitrate_kbps"
        case displayIndex = "display_index"
        case audioSupported = "audio_supported"
        case audioActive = "audio_active"
        case audioMuted = "audio_muted"
        case adaptiveResolution = "adaptive_resolution"
        case pointerMode = "pointer_mode"
    }

    init() {}

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        active = try c.decodeIfPresent(Bool.self, forKey: .active) ?? false
        sessionId = try c.decodeIfPresent(UInt64.self, forKey: .sessionId) ?? 0
        connecting = try c.decodeIfPresent(Bool.self, forKey: .connecting) ?? false
        waking = try c.decodeIfPresent(Bool.self, forKey: .waking) ?? false
        transitionLabel = try c.decodeIfPresent(String.self, forKey: .transitionLabel) ?? ""
        width = try c.decodeIfPresent(UInt32.self, forKey: .width) ?? 0
        height = try c.decodeIfPresent(UInt32.self, forKey: .height) ?? 0
        fps = try c.decodeIfPresent(Float.self, forKey: .fps) ?? 0
        rttMs = try c.decodeIfPresent(Float.self, forKey: .rttMs) ?? 0
        bitrateKbps = try c.decodeIfPresent(UInt32.self, forKey: .bitrateKbps) ?? 0
        transport = try c.decodeIfPresent(String.self, forKey: .transport) ?? ""
        mode = try c.decodeIfPresent(String.self, forKey: .mode) ?? "hybrid"
        codec = try c.decodeIfPresent(String.self, forKey: .codec) ?? ""
        displayIndex = try c.decodeIfPresent(UInt32.self, forKey: .displayIndex) ?? 0
        audioSupported = try c.decodeIfPresent(Bool.self, forKey: .audioSupported) ?? true
        audioActive = try c.decodeIfPresent(Bool.self, forKey: .audioActive) ?? false
        audioMuted = try c.decodeIfPresent(Bool.self, forKey: .audioMuted) ?? true
        adaptiveResolution = try c.decodeIfPresent(Bool.self, forKey: .adaptiveResolution) ?? false
        pointerMode = try c.decodeIfPresent(String.self, forKey: .pointerMode) ?? "trackpad"
    }
}

struct RemoteUiSnapshot: Decodable, Equatable {
    var viewTarget: String?
    var viewTargetLabel: String = "暂无在线设备"
    var canPreview: Bool = false
    var viewOnly: Bool = false
    var interactive: Bool = false
    var accessHint: String = "对方允许远端操控后，可轻点画面进行操作。"
    var isLoading: Bool = false
    var hasFrame: Bool = false
    var error: String?
    var logicalWidth: Float = 0
    var logicalHeight: Float = 0
    var frameSeq: UInt64 = 0
    var requestSeq: UInt64 = 0
    var controlStatusLabel: String = ""
    var viewTargetFingerprint: String?
    var targetScreenOff: Bool = false
    var monitorCount: Int = 1
    var displays: [RemoteDisplayUi] = []
    var routeToken: UInt64 = 0
    var screenLocked: Bool = false
    var privacyCurtainActive: Bool = false
    var privacyMaskDisplay: Bool = false
    var privacyLockOnDisconnect: Bool = false
    var privacyCurtainSupported: Bool = false
    var userViewOnly: Bool = false
    var controlHolderLabel: String?
    var inputFeedback: String?
    var stream = RemoteStreamUiSnapshot()

    enum CodingKeys: String, CodingKey {
        case interactive, error, stream, displays
        case viewTarget = "view_target"
        case viewTargetLabel = "view_target_label"
        case canPreview = "can_preview"
        case viewOnly = "view_only"
        case accessHint = "access_hint"
        case isLoading = "is_loading"
        case hasFrame = "has_frame"
        case logicalWidth = "logical_width"
        case logicalHeight = "logical_height"
        case frameSeq = "frame_seq"
        case requestSeq = "request_seq"
        case controlStatusLabel = "control_status_label"
        case viewTargetFingerprint = "view_target_fingerprint"
        case targetScreenOff = "target_screen_off"
        case monitorCount = "monitor_count"
        case routeToken = "route_token"
        case screenLocked = "screen_locked"
        case privacyCurtainActive = "privacy_curtain_active"
        case privacyMaskDisplay = "privacy_mask_display"
        case privacyLockOnDisconnect = "privacy_lock_on_disconnect"
        case privacyCurtainSupported = "privacy_curtain_supported"
        case userViewOnly = "user_view_only"
        case controlHolderLabel = "control_holder_label"
        case inputFeedback = "input_feedback"
    }

    init() {}

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        viewTarget = try c.decodeIfPresent(String.self, forKey: .viewTarget)
        viewTargetLabel = try c.decodeIfPresent(String.self, forKey: .viewTargetLabel) ?? "暂无在线设备"
        canPreview = try c.decodeIfPresent(Bool.self, forKey: .canPreview) ?? false
        viewOnly = try c.decodeIfPresent(Bool.self, forKey: .viewOnly) ?? false
        interactive = try c.decodeIfPresent(Bool.self, forKey: .interactive) ?? false
        accessHint = try c.decodeIfPresent(String.self, forKey: .accessHint) ?? "对方允许远端操控后，可轻点画面进行操作。"
        isLoading = try c.decodeIfPresent(Bool.self, forKey: .isLoading) ?? false
        hasFrame = try c.decodeIfPresent(Bool.self, forKey: .hasFrame) ?? false
        error = try c.decodeIfPresent(String.self, forKey: .error)
        logicalWidth = try c.decodeIfPresent(Float.self, forKey: .logicalWidth) ?? 0
        logicalHeight = try c.decodeIfPresent(Float.self, forKey: .logicalHeight) ?? 0
        frameSeq = try c.decodeIfPresent(UInt64.self, forKey: .frameSeq) ?? 0
        requestSeq = try c.decodeIfPresent(UInt64.self, forKey: .requestSeq) ?? 0
        controlStatusLabel = try c.decodeIfPresent(String.self, forKey: .controlStatusLabel) ?? ""
        viewTargetFingerprint = try c.decodeIfPresent(String.self, forKey: .viewTargetFingerprint)
        targetScreenOff = try c.decodeIfPresent(Bool.self, forKey: .targetScreenOff) ?? false
        monitorCount = max(1, try c.decodeIfPresent(Int.self, forKey: .monitorCount) ?? 1)
        displays = try c.decodeIfPresent([RemoteDisplayUi].self, forKey: .displays) ?? []
        routeToken = try c.decodeIfPresent(UInt64.self, forKey: .routeToken) ?? 0
        screenLocked = try c.decodeIfPresent(Bool.self, forKey: .screenLocked) ?? false
        privacyCurtainActive = try c.decodeIfPresent(Bool.self, forKey: .privacyCurtainActive) ?? false
        privacyMaskDisplay = try c.decodeIfPresent(Bool.self, forKey: .privacyMaskDisplay) ?? false
        privacyLockOnDisconnect = try c.decodeIfPresent(Bool.self, forKey: .privacyLockOnDisconnect) ?? false
        privacyCurtainSupported = try c.decodeIfPresent(Bool.self, forKey: .privacyCurtainSupported) ?? false
        userViewOnly = try c.decodeIfPresent(Bool.self, forKey: .userViewOnly) ?? false
        controlHolderLabel = try c.decodeIfPresent(String.self, forKey: .controlHolderLabel)
        inputFeedback = try c.decodeIfPresent(String.self, forKey: .inputFeedback)
        stream = try c.decodeIfPresent(RemoteStreamUiSnapshot.self, forKey: .stream) ?? RemoteStreamUiSnapshot()
    }
}

struct CoffeeTableUiSnapshot: Decodable, Equatable {
    var loaded: Bool = false
    var unreadTotal: Int = 0
    var circles: [TableCircleUi] = []
    var activeCircleId: String = ""
    var activeCircleTitle: String = "共享茶几"
    var canSwitchCircle: Bool = false
    var ready: Bool = false
    var manages: Bool = false
    var hasOnlineFiles: Bool = false
    var emptyTitle: String = "暂无茶几"
    var emptySubtitle: String = "在本机新建茶几，或接受附近的邀请"
    var footerHint: String = "茶几成员可见 · 原件由发布设备提供"
    var message: String = ""
    var invitation: TableInvitationUi?
    var members: [TablePartyUi] = []
    var inviteCandidates: [InviteCandidateUi] = []
    var cards: [TableCardUi] = []
    var uploads: [TableUploadUi] = []
    var allPreviewKeys: [String] = []

    enum CodingKeys: String, CodingKey {
        case loaded, circles, ready, manages, message, invitation, members, cards, uploads
        case unreadTotal = "unread_total"
        case activeCircleId = "active_circle_id"
        case activeCircleTitle = "active_circle_title"
        case canSwitchCircle = "can_switch_circle"
        case hasOnlineFiles = "has_online_files"
        case emptyTitle = "empty_title"
        case emptySubtitle = "empty_subtitle"
        case footerHint = "footer_hint"
        case inviteCandidates = "invite_candidates"
        case allPreviewKeys = "all_preview_keys"
    }
}

struct TableCircleUi: Decodable, Identifiable, Equatable {
    let id: String
    let title: String
    let unread: Int
}

struct TableUploadUi: Decodable, Identifiable, Equatable {
    let id: String
    let circle: String
    let name: String
    let count: Int
    let statusText: String

    enum CodingKeys: String, CodingKey {
        case id, circle, name, count
        case statusText = "status_text"
    }
}

struct TableInvitationUi: Decodable, Identifiable, Equatable {
    let token: String
    let name: String
    let code: String
    let title: String

    var id: String { token }
}

struct TablePartyUi: Decodable, Identifiable, Equatable {
    let id: String
    let circle: String
    let label: String
    let displayLabel: String
    let mine: Bool
    let canRemove: Bool

    enum CodingKeys: String, CodingKey {
        case id, circle, label, mine
        case displayLabel = "display_label"
        case canRemove = "can_remove"
    }
}

struct InviteCandidateUi: Decodable, Identifiable, Equatable {
    let id: String
    let name: String
    let displayName: String
    let fingerprint: String
    let addr: String
    let label: String

    enum CodingKeys: String, CodingKey {
        case id, name, fingerprint, addr, label
        case displayName = "display_name"
    }
}

struct TableCardUi: Decodable, Identifiable, Equatable {
    let key: String
    /// `note`, `link`, `image`, `file` or `files`.
    let kind: String
    let link: String
    let fresh: Bool
    let selectable: Bool
    let autoFetch: Bool
    let circle: String
    let name: String
    let owner: String
    let text: String
    let note: String
    let size: UInt64
    let sizeText: String
    let count: Int
    let metaText: String
    let mine: Bool
    let online: Bool
    let offline: Bool
    let hasPreview: Bool
    let spatialX: Float
    let spatialY: Float
    let layer: UInt64
    let fraction: Double?
    let rate: UInt64
    let progressText: String?
    let failed: Bool
    let files: [String]
    let statusLabel: String
    let primaryActionLabel: String

    var id: String { key }
    var fileURLs: [URL] { files.map { URL(fileURLWithPath: $0) } }

    enum CodingKeys: String, CodingKey {
        case key, kind, link, fresh, selectable, circle, name, owner, text, note, size, count, mine, online, offline, layer, fraction, rate, failed, files
        case autoFetch = "auto_fetch"
        case sizeText = "size_text"
        case metaText = "meta_text"
        case hasPreview = "has_preview"
        case spatialX = "spatial_x"
        case spatialY = "spatial_y"
        case progressText = "progress_text"
        case statusLabel = "status_label"
        case primaryActionLabel = "primary_action_label"
    }
}

struct LogEntry: Identifiable, Equatable {
    let id = UUID()
    let timestamp: String
    let level: String
    let message: String
}

struct UiNotice: Identifiable, Equatable {
    let id = UUID()
    let level: String
    let message: String
}

/// Coalesced off-main-thread USP RGBA8 frame puller backed by a reusable `Data` buffer.
private final class UspFramePuller: @unchecked Sendable {
    private let queue = DispatchQueue(label: "com.unbezel.ios.usp-frame", qos: .userInteractive)
    private let lock = NSLock()
    private var pullScheduled = false
    private var reusableBuffer = Data()
    private var lastSeq: Int64 = 0

    func schedulePull(onFrame: @escaping @Sendable (DecodedUspFrame) -> Void) {
        lock.lock()
        if pullScheduled {
            lock.unlock()
            return
        }
        pullScheduled = true
        lock.unlock()

        queue.async { [weak self] in
            guard let self else { return }
            self.lock.lock()
            self.pullScheduled = false
            let previousSeq = self.lastSeq
            self.lock.unlock()

            if let decoded = UnbezelCoreBridge.shared.copyLatestFrame(
                into: &self.reusableBuffer,
                lastSeq: previousSeq
            ) {
                self.lock.lock()
                self.lastSeq = decoded.seq
                self.lock.unlock()
                onFrame(decoded)
            }
        }
    }
}

struct AppReleaseInfo: Equatable {
    let version: String
    let pubDate: String
    let notes: String
}

enum AppUpdateState: Equatable {
    case idle
    case checking
    case upToDate
    case available(AppReleaseInfo)
    case failed(String)
}

/// Shared pasteboard coordinator used by both `UnbezelStore` and `SyncSmsCodeIntent` so
/// app-initiated writes (including sensitive OTP copies) are never echoed back as ordinary offers.
@MainActor
final class PasteboardCoordinator {
    static let shared = PasteboardCoordinator()

    private(set) var isWriting = false
    private(set) var lastObservedChangeCount: Int = UIPasteboard.general.changeCount

    func writeLocal(text: String, sensitive: Bool, expirationDate: Date? = nil) {
        isWriting = true
        if sensitive {
            let expiry = expirationDate ?? Date().addingTimeInterval(120)
            UIPasteboard.general.setItems(
                [[UTType.plainText.identifier: text]],
                options: [
                    .localOnly: true,
                    .expirationDate: expiry,
                ]
            )
        } else {
            // Keep Unbezel-written entries local to this iOS device so Apple Universal Clipboard
            // (Handoff) never rebroadcasts synced plain text back onto a linked Mac.
            UIPasteboard.general.setItems(
                [[UTType.plainText.identifier: text]],
                options: [
                    .localOnly: true,
                ]
            )
        }
        lastObservedChangeCount = UIPasteboard.general.changeCount
        isWriting = false
    }

    func writeLocalImage(data: Data, mimeType: String) {
        isWriting = true
        let utType = DesktopClipboardPullRunner.utType(forMime: mimeType)
        // Keep Unbezel-written images local to this iOS device so Apple Universal Clipboard
        // (Handoff) never rebroadcasts them back onto a linked Mac.
        UIPasteboard.general.setItems(
            [[utType.identifier: data]],
            options: [
                .localOnly: true,
            ]
        )
        lastObservedChangeCount = UIPasteboard.general.changeCount
        isWriting = false
    }

    @discardableResult
    func syncChangeCount() -> Int {
        let current = UIPasteboard.general.changeCount
        lastObservedChangeCount = current
        return current
    }

    func consumeExternalChange() -> String? {
        let board = UIPasteboard.general
        guard !isWriting, board.changeCount != lastObservedChangeCount else {
            return nil
        }
        lastObservedChangeCount = board.changeCount
        guard let text = board.string, !text.isEmpty else { return nil }
        return text
    }
}

private struct PendingPasteboardWrite {
    let text: String
    let sensitive: Bool
    let receivedAt: Date
    let expiresAt: Date
    let sourceDeviceId: String
    let offerId: UInt64
    let sourceRoute: String
    let allowedFingerprints: Set<String>
    let baselineChangeCount: Int
}

@MainActor
final class UnbezelStore: ObservableObject {
    @Published private(set) var snapshot = MobileUiSnapshot()
    @Published private(set) var remoteScreenshot: UIImage?
    @Published private(set) var remoteScreenshotRoute: String?
    @Published private(set) var remoteScreenshotFrameSeq: UInt64 = 0
    @Published private(set) var remoteScreenshotIsUspLive: Bool = false
    @Published private(set) var remoteScreenshotSessionId: UInt64 = 0
    @Published private(set) var isMetalSurfaceAttached: Bool = false
    @Published var autoUnmuteOnHeadphones: Bool = false {
        didSet {
            defaults.set(autoUnmuteOnHeadphones, forKey: autoUnmuteOnHeadphonesKey)
        }
    }
    @Published var pendingRemoteDeepLinkQuery: String?
    @Published var activeNotice: UiNotice?
    @Published var tablePreviews: [String: UIImage] = [:]
    private var tablePreviewOrder: [String] = []
    @Published var remoteTypeInput: String = ""
    @Published private var skippedUpdateVersion: String?

    @Published var localDeviceId: String = ""
    @Published var localDeviceName: String = ""
    @Published var deviceFormFactor: String = "iOS"
    @Published var displaySummary: String = ""
    @Published var fingerprint: String = "----"
    @Published var lanIp: String = ""
    @Published var allowAgent: Bool = false
    @Published var lastOtpSyncSummary: String = ""
    @Published var lastDesktopClipboardPullSummary: String = ""
    @Published var logs: [LogEntry] = []

    // App Updates (check public GitHub Release manifest & guide to TestFlight)
    private var updateChannel = "stable"
    private var reportedAt = Date()
    @Published var updateState: AppUpdateState = .idle {
        didSet {
            reportedAt = Date()
            reportUpdate()
        }
    }
    @Published var showUpdateSheet: Bool = false

    let currentAppVersion: String
    let currentBuildNumber: String

    private var currentEngineId: UInt64 = 0
    private var personalPort = 0
    private var personalProtocol = 0
    private var pendingPasteboardWrite: PendingPasteboardWrite?
    private let bridge = UnbezelCoreBridge.shared
    private let uspFramePuller = UspFramePuller()
    private var pendingUspFrame: DecodedUspFrame?
    private var noticeDismissTask: Task<Void, Never>?
    private let discovery = BonjourDiscovery()
    private var networkMonitor: NetworkPathMonitorService?
    private var deepLinkObserver: NSObjectProtocol?
    private let defaults = UserDefaults.standard
    private var foreground = true
    private var backgroundedAt: Date?
    private let deviceIdKey = "unbezel.ios.device_id"
    private let skippedUpdateVersionKey = "unbezel.ios.skipped_update_version"
    private let autoUnmuteOnHeadphonesKey = "unbezel.ios.auto_unmute_on_headphones"
    nonisolated static let lastOtpSyncSummaryKey = "unbezel.ios.last_otp_sync_summary"
    nonisolated static let lastDesktopClipboardPullSummaryKey = "unbezel.ios.last_desktop_clipboard_pull_summary"
    private static let manifestURL = URL(string: "https://github.com/yomage-ai/unbezel/releases/latest/download/latest.json")!
    private static let releasePageURL = URL(string: "https://github.com/yomage-ai/unbezel/releases/latest")!
    private static let testFlightURL = URL(string: "itms-beta://")!
    static let smsOtpShortcutTemplateName = "Unbezel 同步短信验证码"
    static let smsOtpShortcutTemplateURL = URL(string: "https://www.icloud.com/shortcuts/33a509ca12844f6ca61deee35b3a258a")!
    private var inboxDirURL: URL
    private var isInitialized = false
    private var hasAutoCheckedUpdate = false
    private let shareOutbox = ShareOutbox()
    private var sharedTables: ShareOutbox.Tables?
    private var publishingShares: Set<URL> = []

    private static let timeFormatter: DateFormatter = {
        let df = DateFormatter()
        df.dateFormat = "HH:mm:ss"
        return df
    }()

    var canShare: Bool { snapshot.personal.canShare }

    var canInteractWithRemote: Bool {
        let remote = snapshot.remote
        guard remote.interactive,
              !remote.viewOnly,
              !remote.stream.connecting,
              !remote.stream.waking,
              let target = remote.viewTarget,
              remote.frameSeq > 0 else {
            return false
        }
        // Zero-copy Metal surface mode: frames present directly on GPU without CPU `UIImage` copies.
        if isMetalSurfaceAttached && remote.stream.active && remote.hasFrame {
            return true
        }
        guard remoteScreenshot != nil,
              remoteScreenshotRoute == target else {
            return false
        }
        if remoteScreenshotIsUspLive {
            return remote.stream.sessionId == 0
                || remoteScreenshotSessionId == 0
                || remoteScreenshotSessionId == remote.stream.sessionId
        }
        return remoteScreenshotFrameSeq == remote.frameSeq
    }

    var activeRemoteFrameSeq: UInt64 {
        (isMetalSurfaceAttached && snapshot.remote.stream.active) || remoteScreenshotIsUspLive
            ? snapshot.remote.frameSeq
            : remoteScreenshotFrameSeq
    }

    init() {
        let info = Bundle.main.infoDictionary
        self.currentAppVersion = (info?["CFBundleShortVersionString"] as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .replacingOccurrences(of: "^[vV]", with: "", options: .regularExpression) ?? "0.0.0"
        self.currentBuildNumber = (info?["CFBundleVersion"] as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines) ?? "1"

        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        self.inboxDirURL = docs.appendingPathComponent("UnbezelInbox", isDirectory: true)
        try? FileManager.default.createDirectory(at: inboxDirURL, withIntermediateDirectories: true)

        defaults.removeObject(forKey: "unbezel.ios.savedComputer")
        defaults.removeObject(forKey: "unbezel.ios.last_target")

        let isPad = UIDevice.current.userInterfaceIdiom == .pad
        self.deviceFormFactor = isPad ? "iPad" : "iPhone"
        self.localDeviceName = UIDevice.current.name.isEmpty ? deviceFormFactor : UIDevice.current.name

        if let savedId = defaults.string(forKey: deviceIdKey), !savedId.isEmpty {
            self.localDeviceId = savedId
        } else {
            let prefix = isPad ? "ipad" : "iphone"
            let short = UUID().uuidString.prefix(6).lowercased()
            let generated = "\(prefix)-\(short)"
            defaults.set(generated, forKey: deviceIdKey)
            self.localDeviceId = generated
        }

        self.skippedUpdateVersion = defaults.string(forKey: skippedUpdateVersionKey).map(Self.normalizeVersion)
        self.autoUnmuteOnHeadphones = defaults.bool(forKey: autoUnmuteOnHeadphonesKey)
        setupCallbacks()
        bootEngine()
        startNetworkPathMonitor()
        setupDeepLinkObserver()
        ensureBackgroundReadableStorage()
        loadExistingInboxFilesAsync()
        refreshOtpSyncSummary()
        scheduleInitialUpdateCheck()
        if let pending = RemoteDesktopDeepLinkBridge.shared.consumePendingTargetQuery() {
            pendingRemoteDeepLinkQuery = pending
        }
    }

    static func resolvedDeviceIdentity() -> (inboxDir: String, deviceId: String, deviceName: String) {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        let inbox = docs.appendingPathComponent("UnbezelInbox", isDirectory: true)
        let defaults = UserDefaults.standard
        let isPad = UIDevice.current.userInterfaceIdiom == .pad
        let fallbackForm = isPad ? "iPad" : "iPhone"
        let deviceName = UIDevice.current.name.isEmpty ? fallbackForm : UIDevice.current.name
        let deviceId: String
        if let saved = defaults.string(forKey: "unbezel.ios.device_id"), !saved.isEmpty {
            deviceId = saved
        } else {
            let prefix = isPad ? "ipad" : "iphone"
            let generated = "\(prefix)-\(UUID().uuidString.prefix(6).lowercased())"
            defaults.set(generated, forKey: "unbezel.ios.device_id")
            deviceId = generated
        }
        return (inbox.path, deviceId, deviceName)
    }

    func refreshOtpSyncSummary() {
        lastOtpSyncSummary = defaults.string(forKey: Self.lastOtpSyncSummaryKey) ?? ""
        lastDesktopClipboardPullSummary =
            defaults.string(forKey: Self.lastDesktopClipboardPullSummaryKey) ?? ""
    }

    private func ensureBackgroundReadableStorage() {
        let docs = inboxDirURL.deletingLastPathComponent()
        let urls = [
            docs,
            docs.appendingPathComponent("unbezel-identity.json"),
            docs.appendingPathComponent("personal-space-v1.json"),
            docs.appendingPathComponent("personal-peer-addrs-v1.json"),
        ]
        for url in urls where FileManager.default.fileExists(atPath: url.path) {
            try? FileManager.default.setAttributes(
                [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication],
                ofItemAtPath: url.path
            )
        }
    }

    private func setupCallbacks() {
        bridge.setEventHandler { [weak self] jsonStr in
            Task { @MainActor in
                self?.handleCoreEvent(jsonStr)
            }
        }
        bridge.setFrameHandler { [weak self] _ in
            guard let self else { return }
            self.uspFramePuller.schedulePull { [weak self] decoded in
                DispatchQueue.main.async {
                    self?.applyDecodedUspFrame(decoded)
                }
            }
        }
        discovery.onPeersChanged = { [weak self] peers in
            Task { @MainActor in
                self?.discoveryChanged(peers)
            }
        }
        discovery.onLog = { [weak self] level, msg in
            Task { @MainActor in
                self?.appendLog(level: level, message: msg)
            }
        }
    }

    private func applyDecodedUspFrame(_ frame: DecodedUspFrame) {
        let remote = snapshot.remote
        if remote.stream.sessionId > 0 && frame.sessionId != remote.stream.sessionId {
            return
        }
        if let target = remote.viewTarget {
            remoteScreenshot = frame.image
            remoteScreenshotRoute = target
            remoteScreenshotIsUspLive = true
            remoteScreenshotSessionId = frame.sessionId
            remoteScreenshotFrameSeq = remote.frameSeq
            pendingUspFrame = nil
        } else if remote.stream.active || remote.stream.connecting || remote.stream.waking {
            pendingUspFrame = frame
        }
    }

    func showNotice(level: String, message: String) {
        let trimmed = message.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        activeNotice = UiNotice(level: level, message: trimmed)
        noticeDismissTask?.cancel()
        noticeDismissTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: 3_500_000_000)
            guard !Task.isCancelled else { return }
            self?.activeNotice = nil
        }
    }

    func dismissNotice() {
        noticeDismissTask?.cancel()
        noticeDismissTask = nil
        activeNotice = nil
    }

    private func bootEngine() {
        guard !isInitialized else { return }
        isInitialized = true

        let screen = UIScreen.main
        let native = screen.nativeBounds
        let scale = max(Float(screen.scale), 1.0)
        let widthPx = UInt32(max(native.width, 1))
        let heightPx = UInt32(max(native.height, 1))

        let isPad = UIDevice.current.userInterfaceIdiom == .pad
        let approxPpi: Float = isPad ? 264.0 : 460.0
        let physWMm = Float(widthPx) / approxPpi * 25.4
        let physHMm = Float(heightPx) / approxPpi * 25.4

        self.displaySummary = "\(widthPx)×\(heightPx)px · \(Int(physWMm))×\(Int(physHMm))mm"
        self.lanIp = bridge.detectLanIp() ?? "未检测到局域网 IP"

        let res = bridge.initialize(
            deviceId: localDeviceId,
            deviceName: localDeviceName,
            widthPx: widthPx,
            heightPx: heightPx,
            physWMm: physWMm,
            physHMm: physHMm,
            scaleFactor: scale,
            role: "pocket",
            inboxDir: inboxDirURL.path
        )
        if let engineIdNum = res["engine_id"] as? NSNumber {
            self.currentEngineId = engineIdNum.uint64Value
        }
        if let fp = res["fingerprint"] as? String {
            self.fingerprint = fp
        }
        if let snapObj = res["snapshot"],
           let data = try? JSONSerialization.data(withJSONObject: snapObj),
           let decoded = try? JSONDecoder().decode(MobileUiSnapshot.self, from: data) {
            applySnapshot(decoded)
        }
        if let err = res["error"] as? String {
            appendLog(level: "error", message: "初始化失败: \(err)")
        }

        if let info = res["personal"] as? [String: Any] {
            personalPort = info["port"] as? Int ?? 0
            personalProtocol = info["protocol"] as? Int ?? 0
            reportUpdate()
            advertisePersonal()
        }
        discovery.startBrowsing(localDeviceId: localDeviceId)
    }

    private func advertisePersonal() {
        guard foreground, personalPort > 0 else { return }
        discovery.startAdvertising(
            deviceId: localDeviceId,
            deviceName: localDeviceName,
            fingerprint: fingerprint,
            port: personalPort,
            version: personalProtocol
        )
    }

    @discardableResult
    func dispatchAction(_ action: String, _ fields: [String: Any] = [:]) -> Bool {
        var payload = fields
        payload["action"] = action
        let result = bridge.dispatchAction(payload)
        return result["ok"] as? Bool == true
    }

    private func applySnapshot(_ next: MobileUiSnapshot) {
        if next.engineId > 0 && snapshot.engineId > 0 {
            if next.engineId < snapshot.engineId { return }
            if next.engineId == snapshot.engineId && next.snapshotVersion < snapshot.snapshotVersion { return }
        } else if next.engineId == snapshot.engineId && next.snapshotVersion > 0 && next.snapshotVersion < snapshot.snapshotVersion {
            return
        }

        if next.remote.viewTarget != snapshot.remote.viewTarget {
            remoteTypeInput = ""
            pendingUspFrame = nil
        }
        let streamBusy = next.remote.stream.active || next.remote.stream.connecting || next.remote.stream.waking
        let sessionMismatch = remoteScreenshotIsUspLive
            && next.remote.stream.sessionId > 0
            && remoteScreenshotSessionId > 0
            && remoteScreenshotSessionId != next.remote.stream.sessionId
        if remoteScreenshot != nil && (remoteScreenshotRoute != next.remote.viewTarget || sessionMismatch) {
            clearRemoteImage()
        } else if !next.remote.hasFrame && !next.remote.isLoading && !streamBusy {
            clearRemoteImage()
        }
        if remoteScreenshotIsUspLive && remoteScreenshot != nil && remoteScreenshotRoute == next.remote.viewTarget {
            remoteScreenshotFrameSeq = next.remote.frameSeq
        }
        if remoteScreenshot == nil,
           let pending = pendingUspFrame,
           let target = next.remote.viewTarget,
           next.remote.stream.sessionId == 0 || next.remote.stream.sessionId == pending.sessionId {
            remoteScreenshot = pending.image
            remoteScreenshotRoute = target
            remoteScreenshotIsUspLive = true
            remoteScreenshotSessionId = pending.sessionId
            remoteScreenshotFrameSeq = next.remote.frameSeq
            pendingUspFrame = nil
        } else if !streamBusy {
            pendingUspFrame = nil
        }

        let validPreviewKeys = Set(next.table.allPreviewKeys)
        if !tablePreviews.isEmpty {
            let stale = tablePreviews.keys.filter { !validPreviewKeys.contains($0) }
            for key in stale {
                tablePreviews.removeValue(forKey: key)
            }
            if !stale.isEmpty {
                tablePreviewOrder.removeAll { !validPreviewKeys.contains($0) }
            }
        }

        validatePendingPasteboardWrite(against: next.personal)
        let tablesJustLoaded = next.table.loaded && !snapshot.table.loaded
        snapshot = next
        syncShareExtension()
        if tablesJustLoaded { publishSharedContent() }
        if !next.fingerprint.isEmpty {
            fingerprint = next.fingerprint
        }
    }

    private func clearRemoteImage() {
        remoteScreenshot = nil
        remoteScreenshotRoute = nil
        remoteScreenshotFrameSeq = 0
        remoteScreenshotIsUspLive = false
        remoteScreenshotSessionId = 0
        pendingUspFrame = nil
    }

    private func storeTablePreview(key: String, image: UIImage) {
        guard snapshot.table.allPreviewKeys.contains(key) else { return }
        tablePreviews[key] = image
        tablePreviewOrder.removeAll { $0 == key }
        tablePreviewOrder.append(key)
        var evicted: [String] = []
        while tablePreviewOrder.count > 64 {
            let oldest = tablePreviewOrder.removeFirst()
            tablePreviews.removeValue(forKey: oldest)
            evicted.append(oldest)
        }
        if !evicted.isEmpty {
            dispatchAction("table_preview_evicted", ["keys": evicted])
        }
    }

    private func validatePendingPasteboardWrite(against personal: PersonalUiSnapshot) {
        guard let pending = pendingPasteboardWrite else { return }
        let now = Date()
        if now >= pending.expiresAt || personal.blocked || !personal.joined {
            pendingPasteboardWrite = nil
            return
        }
        let nextAllowed = Set(personal.members.filter { !$0.paused }.map(\.fingerprint))
        if !pending.allowedFingerprints.isSubset(of: nextAllowed) {
            pendingPasteboardWrite = nil
            return
        }
        let sourceStillConnected = personal.members.contains {
            $0.online && $0.route == pending.sourceRoute && $0.peerId == pending.sourceDeviceId
        }
        if !sourceStillConnected {
            pendingPasteboardWrite = nil
        }
    }

    // MARK: - Discovery & Controls

    private func discoveryChanged(_ peers: [DiscoveredLanPeer]) {
        let encoded: [[String: Any]] = peers.map { p in
            [
                "id": p.id,
                "name": p.name,
                "platform": p.platform,
                "fingerprint": p.fingerprint,
                "addr": p.addr,
                "supports_tables": p.supportsTables,
            ]
        }
        if personalPort > 0 {
            dispatchAction("set_nearby_peers", ["peers": encoded])
        }
    }

    func refreshDiscovery() {
        lanIp = bridge.detectLanIp() ?? lanIp
        discovery.refresh()
        if personalPort > 0 { dispatchAction("refresh") }
    }

    func updateAllowAgent(_ newValue: Bool) {
        allowAgent = newValue
        bridge.setAllowAgent(newValue)
    }

    // MARK: - Targets & Clipboard

    @discardableResult
    func selectFileTarget(_ route: String?) -> Bool {
        dispatchAction("select_file_target", ["route": route ?? NSNull()])
    }

    func selectViewTarget(_ route: String?) {
        dispatchAction("select_view_target", ["route": route ?? NSNull()])
    }

    func pasteboardDidChange() {
        guard foreground, UIApplication.shared.applicationState == .active, canShare else { return }
        if let text = PasteboardCoordinator.shared.consumeExternalChange() {
            bridge.pushClipboard(text, manual: false)
        }
    }

    func pushLocalClipboard() {
        guard let text = UIPasteboard.general.string, !text.isEmpty else {
            dispatchAction("report_clipboard_push", ["ok": false, "char_count": 0])
            return
        }
        let ok = bridge.pushClipboard(text, manual: true)
        dispatchAction("report_clipboard_push", ["ok": ok, "char_count": ok ? text.count : 0])
    }

    func pullRemoteClipboard() {
        dispatchAction("pull_clipboard")
    }

    // MARK: - SMS OTP Quick Setup

    func copyLocalOnly(_ text: String, expiresAfter seconds: TimeInterval = 60) {
        PasteboardCoordinator.shared.writeLocal(
            text: text,
            sensitive: true,
            expirationDate: Date().addingTimeInterval(seconds)
        )
    }

    func openSmsOtpShortcutTemplate() async -> Bool {
        await UIApplication.shared.open(Self.smsOtpShortcutTemplateURL)
    }

    func openSmsOtpShortcutEditor() async -> Bool {
        var components = URLComponents()
        components.scheme = "shortcuts"
        components.host = "open-shortcut"
        components.queryItems = [
            URLQueryItem(name: "name", value: Self.smsOtpShortcutTemplateName),
        ]
        var candidates: [URL] = []
        if let editorURL = components.url { candidates.append(editorURL) }
        for raw in ["shortcuts://automations", "shortcuts://"] {
            if let url = URL(string: raw) { candidates.append(url) }
        }
        for url in candidates {
            if await UIApplication.shared.open(url) { return true }
        }
        return false
    }

    func openShortcutsCreateAutomation() async -> Bool {
        let candidates = [
            "shortcuts://create-automation",
            "shortcuts://automations",
            "shortcuts://",
        ].compactMap(URL.init(string:))
        for url in candidates {
            if await UIApplication.shared.open(url) { return true }
        }
        return false
    }

    func sendTestOtp() async -> (ok: Bool, code: String?, message: String) {
        let personal = snapshot.personal
        if personal.blocked {
            return (false, nil, "名册未能保存，请先回到「工作空间」页点击「重新保存」")
        }
        if !personal.joined {
            return (false, nil, "请先在「工作空间」页添加一台个人设备后再测试")
        }
        if !personal.canShare {
            return (false, nil, "当前没有在线的个人设备，请先在电脑或其他设备上打开 Unbezel")
        }

        let synthetic = String(format: "%06d", Int.random(in: 100_000...999_999))
        let sampleMessage = "【Unbezel 测试】您的验证码为 \(synthetic)，5分钟内有效"
        let extracted = await Task.detached(priority: .userInitiated) {
            UnbezelCoreBridge.shared.extractOtp(sampleMessage)
        }.value

        guard let otp = extracted else {
            return (false, nil, "验证码识别自检失败，请稍后重试")
        }

        PasteboardCoordinator.shared.writeLocal(text: otp.code, sensitive: true)
        let sent = await Task.detached(priority: .userInitiated) {
            UnbezelCoreBridge.shared.pushOtp(code: otp.code, sender: nil)
        }.value

        if sent > 0 {
            appendLog(level: "ok", message: "已发送测试验证码到 \(sent) 台在线设备")
            return (true, otp.code, "已发送测试验证码 \(otp.code) 到 \(sent) 台在线设备，现在去电脑按 ⌘V / Ctrl+V 即可验证。")
        }
        return (false, nil, "暂未送到在线设备，请确认两台设备在同一局域网且保持连接。")
    }

    struct DesktopClipboardTestResult {
        let ok: Bool
        let previewImage: UIImage?
        let message: String
    }

    func testFetchDesktopClipboard(preferImageOnly: Bool = false) async -> DesktopClipboardTestResult {
        let personal = snapshot.personal
        if personal.blocked {
            return DesktopClipboardTestResult(
                ok: false,
                previewImage: nil,
                message: "名册未能保存，请先回到「工作空间」页点击「重新保存」"
            )
        }
        if !personal.joined {
            return DesktopClipboardTestResult(
                ok: false,
                previewImage: nil,
                message: "请先在「工作空间」页添加一台电脑后再测试"
            )
        }
        let outcome = await DesktopClipboardPullRunner.fetch(
            preference: preferImageOnly ? "image" : "auto",
            onlyIfNewer: false,
            targetDevice: nil
        )
        refreshOtpSyncSummary()
        switch outcome {
        case let .fetchedImage(data, mimeType, sourceName):
            PasteboardCoordinator.shared.writeLocalImage(data: data, mimeType: mimeType)
            let img = UIImage(data: data)
            let kb = max(1, data.count / 1024)
            appendLog(level: "ok", message: "已从 \(sourceName) 拉取图片剪贴板（\(kb) KB）并写入本机")
            return DesktopClipboardTestResult(
                ok: true,
                previewImage: img,
                message: "已从「\(sourceName)」获取截图（\(kb) KB）并复制到本机剪贴板，现在切到微信或飞书点「粘贴」即可发送。"
            )
        case let .fetchedText(text, sourceName):
            PasteboardCoordinator.shared.writeLocal(text: text, sensitive: false)
            appendLog(level: "ok", message: "已从 \(sourceName) 拉取文本剪贴板（\(text.count) 字）并写入本机")
            return DesktopClipboardTestResult(
                ok: true,
                previewImage: nil,
                message: "已从「\(sourceName)」获取文本（\(text.count) 字）并复制到本机剪贴板。"
            )
        case let .unchanged(sourceName):
            return DesktopClipboardTestResult(
                ok: true,
                previewImage: nil,
                message: "「\(sourceName)」的剪贴板内容未变化。"
            )
        case let .tooLarge(byteLen, sourceName):
            let mb = String(format: "%.1f", Double(byteLen) / (1024.0 * 1024.0))
            return DesktopClipboardTestResult(
                ok: false,
                previewImage: nil,
                message: "「\(sourceName)」的剪贴板图片过大（\(mb) MB，上限 16 MB）。"
            )
        case let .denied(sourceName):
            return DesktopClipboardTestResult(
                ok: false,
                previewImage: nil,
                message: "「\(sourceName)」拒绝了剪贴板读取，请确认该电脑处于个人模式且允许跨设备剪贴板同步。"
            )
        case .empty:
            return DesktopClipboardTestResult(
                ok: false,
                previewImage: nil,
                message: "电脑当前剪贴板为空，或内容类型暂不支持（先在电脑飞书/微信截一张图再点测试）。"
            )
        case .offline:
            return DesktopClipboardTestResult(
                ok: false,
                previewImage: nil,
                message: "局域网内暂无在线电脑，请确认电脑已打开 Unbezel 且处于同一局域网。"
            )
        case .blocked:
            return DesktopClipboardTestResult(
                ok: false,
                previewImage: nil,
                message: "当前未加入个人空间或名册受限。"
            )
        case let .failed(err):
            return DesktopClipboardTestResult(ok: false, previewImage: nil, message: err)
        }
    }

    func onAppWillResignActive() {
        releaseAllInput()
        if isMetalSurfaceAttached {
            detachVideoSurfaceSync()
        }
    }

    func onAppEnteredBackground() {
        guard foreground else { return }
        foreground = false
        backgroundedAt = Date()
        releaseAllInput()
        detachVideoSurfaceSync()
        if personalPort > 0 {
            setAppForeground(false)
        }
        if snapshot.remote.stream.active || snapshot.remote.stream.connecting || snapshot.remote.stream.waking {
            stopRemoteStream()
        }
        ensureBackgroundReadableStorage()
        discovery.stopAdvertising()
        discovery.stopBrowsing()
    }

    func onAppBecameActive() {
        let currentCount = UIPasteboard.general.changeCount
        foreground = true
        if personalPort > 0 {
            setAppForeground(true)
        }
        validatePendingPasteboardWrite(against: snapshot.personal)
        if let pending = pendingPasteboardWrite {
            pendingPasteboardWrite = nil
            if Date() < pending.expiresAt && currentCount == pending.baselineChangeCount {
                PasteboardCoordinator.shared.writeLocal(
                    text: pending.text,
                    sensitive: pending.sensitive,
                    expirationDate: pending.expiresAt
                )
            } else {
                PasteboardCoordinator.shared.syncChangeCount()
            }
        } else {
            PasteboardCoordinator.shared.syncChangeCount()
        }
        refreshOtpSyncSummary()
        if let pendingQuery = RemoteDesktopDeepLinkBridge.shared.consumePendingTargetQuery() {
            pendingRemoteDeepLinkQuery = pendingQuery
        }
        if let since = backgroundedAt {
            backgroundedAt = nil
            let elapsed = max(0, Int(Date().timeIntervalSince(since) * 1000))
            if personalPort > 0 {
                dispatchAction("wake", ["background_ms": elapsed])
            }
        }
        refreshDiscovery()
        syncShareExtension()
        publishSharedContent()
    }

    private func startNetworkPathMonitor() {
        let monitor = NetworkPathMonitorService { [weak self] epoch in
            Task { @MainActor [weak self] in
                guard let self, self.personalPort > 0 else { return }
                self.lanIp = self.bridge.detectLanIp() ?? self.lanIp
                self.notifyNetworkChanged(interfaceEpoch: epoch)
            }
        }
        networkMonitor = monitor
        monitor.start()
    }

    private func setupDeepLinkObserver() {
        deepLinkObserver = NotificationCenter.default.addObserver(
            forName: RemoteDesktopDeepLinkBridge.pendingTargetNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor [weak self] in
                if let query = RemoteDesktopDeepLinkBridge.shared.consumePendingTargetQuery() {
                    self?.pendingRemoteDeepLinkQuery = query
                }
            }
        }
    }

    func handleDeepLink(_ url: URL) {
        guard url.scheme?.lowercased() == "unbezel" else { return }
        let host = url.host?.lowercased() ?? ""
        if host == "remote" || url.path.lowercased().contains("remote") {
            let comps = URLComponents(url: url, resolvingAgainstBaseURL: false)
            let target = comps?.queryItems?.first(where: { $0.name == "target" || $0.name == "device" })?.value
            let cleaned = target?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            pendingRemoteDeepLinkQuery = cleaned.isEmpty ? "__auto__" : cleaned
        }
    }

    func resolveMemberForDeepLink(query: String) -> PersonalMemberUi? {
        let members = snapshot.personal.members.filter { !$0.paused }
        if query == "__auto__" || query.isEmpty {
            return members.first(where: { $0.reachable && $0.platformKind != "mobile" })
                ?? members.first(where: \.reachable)
        }
        let lower = query.lowercased()
        if let exact = members.first(where: {
            $0.fingerprint.lowercased() == lower
                || $0.route?.lowercased() == lower
                || $0.peerId?.lowercased() == lower
                || $0.displayName.lowercased() == lower
                || $0.code.lowercased() == lower
        }) {
            return exact
        }
        return members.first(where: {
            $0.displayName.lowercased().contains(lower) || $0.name.lowercased().contains(lower)
        })
    }

    func sendPickedPhotosToTarget(_ items: [PhotosPickerItem], expectedTarget: String) {
        guard !items.isEmpty, !expectedTarget.isEmpty else { return }
        let count = items.count
        showNotice(level: "info", message: "正在投递 \(count) 项相册内容到当前桌面…")
        Task { [weak self] in
            guard let self else { return }
            let stagingDir = FileManager.default.temporaryDirectory
                .appendingPathComponent("unbezel-outgoing", isDirectory: true)
                .appendingPathComponent(UUID().uuidString, isDirectory: true)
            do {
                let staged = try await Task.detached(priority: .userInitiated) { () -> [URL] in
                    try FileManager.default.createDirectory(at: stagingDir, withIntermediateDirectories: true)
                    return try await TableStaging.load(items, into: stagingDir)
                }.value
                var sentCount = 0
                for fileUrl in staged {
                    if self.dispatchAction("send_file", ["expected_target": expectedTarget, "path": fileUrl.path]) {
                        sentCount += 1
                    }
                }
                if sentCount > 0 {
                    self.showNotice(level: "ok", message: "已将 \(sentCount) 项相册内容投递至当前桌面收件箱")
                }
            } catch {
                try? FileManager.default.removeItem(at: stagingDir)
                self.appendLog(level: "error", message: "读取所选相册内容失败: \(error.localizedDescription)")
                self.showNotice(level: "error", message: "读取所选照片失败，请重试")
            }
        }
    }

    // MARK: - Direct File Transfer & Remote Control

    func sendPickedFile(url: URL, expectedTarget: String) {
        let needsScope = url.startAccessingSecurityScopedResource()
        defer {
            if needsScope { url.stopAccessingSecurityScopedResource() }
        }
        do {
            let stagingDir = FileManager.default.temporaryDirectory
                .appendingPathComponent("unbezel-outgoing", isDirectory: true)
                .appendingPathComponent(UUID().uuidString, isDirectory: true)
            try FileManager.default.createDirectory(at: stagingDir, withIntermediateDirectories: true)
            let dest = stagingDir.appendingPathComponent(url.lastPathComponent)
            if FileManager.default.fileExists(atPath: dest.path) {
                try FileManager.default.removeItem(at: dest)
            }
            try FileManager.default.copyItem(at: url, to: dest)
            dispatchAction("send_file", ["expected_target": expectedTarget, "path": dest.path])
        } catch {
            appendLog(level: "error", message: "读取所选文件失败: \(error.localizedDescription)")
        }
    }

    func takeShelfItem(_ item: ParkedShelfUi) {
        dispatchAction("take_shelf", ["payload_id": item.payloadId])
    }

    func refreshRemoteScreenshot() {
        dispatchAction("request_screenshot")
    }

    // MARK: - Cross-WAN Relay & Unified Workspace Actions

    @discardableResult
    func saveRelayConfig(
        enabled: Bool,
        mode: String,
        controlAddr: String,
        tlsSha256Pin: String,
        nodeName: String,
        bearerToken: String? = nil,
        clearToken: Bool = false,
        onDemandOnly: Bool,
        syncClipboardOverWan: Bool,
        autoUpgradeLan: Bool,
        enableP2p: Bool
    ) -> Bool {
        var fields: [String: Any] = [
            "enabled": enabled,
            "mode": mode,
            "control_addr": controlAddr,
            "tls_sha256_pin": tlsSha256Pin,
            "node_name": nodeName,
            "clear_token": clearToken,
            "on_demand_only": onDemandOnly,
            "sync_clipboard_over_wan": syncClipboardOverWan,
            "auto_upgrade_lan": autoUpgradeLan,
            "enable_p2p": enableP2p,
        ]
        if let bearerToken, !bearerToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            fields["bearer_token"] = bearerToken.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        return dispatchAction("save_relay_config", fields)
    }

    @discardableResult
    func importRelayUri(_ uri: String) -> Bool {
        dispatchAction("import_relay_uri", ["uri": uri])
    }

    @discardableResult
    func exportRelayUri() -> Bool {
        dispatchAction("export_relay_uri")
    }

    @discardableResult
    func testRelayConnection(
        controlAddr: String? = nil,
        tlsSha256Pin: String? = nil,
        bearerToken: String? = nil
    ) -> Bool {
        var fields: [String: Any] = [:]
        if let controlAddr, !controlAddr.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            fields["control_addr"] = controlAddr.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        if let tlsSha256Pin, !tlsSha256Pin.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            fields["tls_sha256_pin"] = tlsSha256Pin.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        if let bearerToken, !bearerToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            fields["bearer_token"] = bearerToken.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        return dispatchAction("test_relay_connection", fields)
    }

    @discardableResult
    func connectWanPeer(fingerprint: String, openStream: Bool = true) -> Bool {
        dispatchAction("connect_wan_peer", [
            "fingerprint": fingerprint,
            "open_stream": openStream,
        ])
    }

    @discardableResult
    func startRemoteStream(
        route: String? = nil,
        mode: String? = nil,
        maxWidth: UInt32? = nil,
        targetFps: UInt32? = nil,
        displayIndex: UInt32? = nil,
        enableAudio: Bool? = nil
    ) -> Bool {
        var fields: [String: Any] = [:]
        if let route, !route.isEmpty { fields["route"] = route }
        if let mode, !mode.isEmpty { fields["mode"] = mode }
        if let maxWidth { fields["max_width"] = maxWidth }
        if let targetFps { fields["target_fps"] = targetFps }
        if let displayIndex { fields["display_index"] = displayIndex }
        if let enableAudio { fields["enable_audio"] = enableAudio }
        return dispatchAction("start_remote_stream", fields)
    }

    @discardableResult
    func stopRemoteStream() -> Bool {
        bridge.releaseAllInput()
        return dispatchAction("stop_remote_stream")
    }

    @discardableResult
    func setStreamAudioMuted(_ muted: Bool) -> Bool {
        dispatchAction("set_stream_audio_muted", ["muted": muted])
    }

    @discardableResult
    func setAdaptiveDisplay(
        enabled: Bool,
        width: UInt32,
        height: UInt32,
        scaleFactor: Float,
        displayIndex: UInt32
    ) -> Bool {
        dispatchAction("set_adaptive_display", [
            "enabled": enabled,
            "width": width,
            "height": height,
            "scale_factor": scaleFactor,
            "display_index": displayIndex,
        ])
    }

    @discardableResult
    func wakeRemoteDisplay(target: String? = nil, openStream: Bool = true) -> Bool {
        var fields: [String: Any] = ["open_stream": openStream]
        if let target, !target.isEmpty {
            fields["target"] = target
        }
        return dispatchAction("wake_remote_display", fields)
    }

    @discardableResult
    func switchWorkspaceTarget(
        _ target: String,
        mode: String? = nil,
        maxWidth: UInt32? = nil,
        targetFps: UInt32? = nil,
        displayIndex: UInt32? = nil,
        enableAudio: Bool? = nil
    ) -> Bool {
        bridge.releaseAllInput()
        var fields: [String: Any] = ["target": target]
        if let mode, !mode.isEmpty { fields["mode"] = mode }
        if let maxWidth { fields["max_width"] = maxWidth }
        if let targetFps { fields["target_fps"] = targetFps }
        if let displayIndex { fields["display_index"] = displayIndex }
        if let enableAudio { fields["enable_audio"] = enableAudio }
        return dispatchAction("switch_workspace_target", fields)
    }

    @discardableResult
    func setPointerMode(_ mode: String) -> Bool {
        dispatchAction("set_pointer_mode", ["mode": mode])
    }

    @discardableResult
    func setRemotePrivacyCurtain(maskDisplay: Bool, lockOnDisconnect: Bool) -> Bool {
        dispatchAction("set_remote_privacy_curtain", [
            "mask_display": maskDisplay,
            "lock_on_disconnect": lockOnDisconnect,
        ])
    }

    @discardableResult
    func setRemoteViewOnly(_ viewOnly: Bool) -> Bool {
        dispatchAction("set_remote_view_only", ["view_only": viewOnly])
    }

    @discardableResult
    func setRemoteAudioMuted(_ muted: Bool) -> Bool {
        dispatchAction("set_remote_audio_muted", ["muted": muted])
    }

    @discardableResult
    func setAppForeground(_ foreground: Bool) -> Bool {
        dispatchAction("set_app_foreground", ["foreground": foreground])
    }

    @discardableResult
    func notifyNetworkChanged(interfaceEpoch: UInt64) -> Bool {
        dispatchAction("notify_network_changed", ["interface_epoch": interfaceEpoch])
    }

    @discardableResult
    func sendWakeOnLan(peerId: String) -> Bool {
        dispatchAction("send_wake_on_lan", ["peer_id": peerId])
    }

    @discardableResult
    func setAwayDesktopNotifications(_ enabled: Bool) -> Bool {
        dispatchAction("set_away_desktop_notifications", ["enabled": enabled])
    }

    @discardableResult
    func sendRemoteInputText(_ text: String) -> Bool {
        guard !text.isEmpty else { return false }
        return dispatchAction("send_remote_input_text", ["text": text])
    }

    // MARK: - Hot-Path Remote Input Wrappers

    func setRemoteControl(route: String?, keyboardCapture: Bool) {
        bridge.setRemoteControl(route: route, keyboardCapture: keyboardCapture)
    }

    func sendPointerMove(normalizedX: Float, normalizedY: Float) {
        guard canInteractWithRemote, let route = snapshot.remote.viewTarget else { return }
        let nx = min(max(normalizedX, 0), 1)
        let ny = min(max(normalizedY, 0), 1)
        bridge.pointerMove(route: route, x: nx, y: ny)
    }

    func sendMouseButton(normalizedX: Float, normalizedY: Float, button: UInt8, down: Bool) {
        guard let route = snapshot.remote.viewTarget else { return }
        if down && !canInteractWithRemote { return }
        let nx = min(max(normalizedX, 0), 1)
        let ny = min(max(normalizedY, 0), 1)
        bridge.mouseButton(route: route, x: nx, y: ny, button: button, down: down)
    }

    func sendHotPathScroll(normalizedX: Float, normalizedY: Float, dx: Float, dy: Float) {
        guard canInteractWithRemote, let route = snapshot.remote.viewTarget else { return }
        let nx = min(max(normalizedX, 0), 1)
        let ny = min(max(normalizedY, 0), 1)
        bridge.scroll(route: route, x: nx, y: ny, dx: dx, dy: dy)
    }

    func sendRemoteKey(code: String, down: Bool) {
        guard let route = snapshot.remote.viewTarget else { return }
        if down && !canInteractWithRemote { return }
        bridge.key(route: route, code: code, down: down)
    }

    func sendRemoteHotkey(modifiers: [String], key: String) {
        guard canInteractWithRemote, let route = snapshot.remote.viewTarget else { return }
        let csv = modifiers.isEmpty ? nil : modifiers.joined(separator: ",")
        bridge.hotkey(route: route, modifiersCsv: csv, key: key)
    }

    func releaseAllInput() {
        bridge.releaseAllInput()
    }

    // MARK: - Zero-Copy Metal Surface, Viewport Transform, Relative Token Input & Cursor

    func setMetalSurfaceAttached(_ attached: Bool) {
        if isMetalSurfaceAttached != attached {
            isMetalSurfaceAttached = attached
        }
    }

    func detachVideoSurfaceSync() {
        isMetalSurfaceAttached = false
        bridge.detachVideoSurface()
    }

    func setViewportTransform(_ transform: ViewportTransformState) {
        let t = transform.sanitized()
        bridge.setViewportTransform(
            zoom: t.zoom,
            panX: t.panX,
            panY: t.panY,
            magnifierActive: t.magnifierActive,
            magnifierX: t.magnifierX,
            magnifierY: t.magnifierY,
            magnifierZoom: t.magnifierZoom
        )
    }

    func setRelativeLock(routeToken: UInt64, locked: Bool) {
        bridge.setRelativeLock(routeToken: routeToken, locked: locked)
    }

    func sendPointerDelta(routeToken: UInt64, dx: Float, dy: Float) {
        guard canInteractWithRemote, routeToken != 0 else { return }
        bridge.pointerDelta(routeToken: routeToken, dx: dx, dy: dy)
    }

    func sendRelativeMouseButton(routeToken: UInt64, button: UInt8, down: Bool) {
        guard routeToken != 0 else { return }
        if down && !canInteractWithRemote { return }
        bridge.relativeMouseButton(routeToken: routeToken, button: button, down: down)
    }

    func sendRelativeScroll(routeToken: UInt64, dx: Float, dy: Float) {
        guard canInteractWithRemote, routeToken != 0 else { return }
        bridge.relativeScroll(routeToken: routeToken, dx: dx, dy: dy)
    }

    func sendRemoteInputTextDirect(_ text: String) {
        guard !text.isEmpty, canInteractWithRemote else { return }
        bridge.inputText(text)
    }

    func latestCursor() -> RemoteCursorMeta? {
        bridge.latestCursor()
    }

    func latestCursorNormalized() -> CGPoint? {
        guard let meta = bridge.latestCursor() else { return nil }
        let remote = snapshot.remote
        let srcW = remote.stream.width > 0
            ? Float(remote.stream.width)
            : max(remote.logicalWidth, 1.0)
        let srcH = remote.stream.height > 0
            ? Float(remote.stream.height)
            : max(remote.logicalHeight, 1.0)
        guard srcW > 1, srcH > 1 else { return nil }
        let nx = min(max(meta.x / srcW, 0.0), 1.0)
        let ny = min(max(meta.y / srcH, 0.0), 1.0)
        return CGPoint(x: CGFloat(nx), y: CGFloat(ny))
    }

    func sendRemoteClick(
        expectedRoute: String,
        frameSeq: UInt64,
        normalizedX: CGFloat,
        normalizedY: CGFloat,
        button: UInt8 = 0,
        count: UInt8 = 1
    ) {
        guard canInteractWithRemote,
              remoteScreenshotRoute == expectedRoute,
              activeRemoteFrameSeq == frameSeq else { return }
        dispatchAction("remote_click", [
            "expected_route": expectedRoute,
            "frame_seq": frameSeq,
            "normalized_x": Float(normalizedX),
            "normalized_y": Float(normalizedY),
            "button": button,
            "count": count,
        ])
    }

    func sendRemoteScroll(dx: Float, dy: Float) {
        guard canInteractWithRemote, let route = remoteScreenshotRoute else { return }
        dispatchAction("remote_scroll", [
            "expected_route": route,
            "frame_seq": activeRemoteFrameSeq,
            "dx": dx,
            "dy": dy,
        ])
    }

    func sendRemoteText() {
        let text = remoteTypeInput
        guard !text.isEmpty, canInteractWithRemote, let route = remoteScreenshotRoute else { return }
        remoteTypeInput = ""
        dispatchAction("remote_type_text", [
            "expected_route": route,
            "frame_seq": activeRemoteFrameSeq,
            "text": text,
        ])
    }

    func exportLogsText() -> String {
        logs.map { "[\($0.timestamp)] [\($0.level.uppercased())] \($0.message)" }.joined(separator: "\n")
    }

    // MARK: - Shared Coffee Table

    func takeTableCard(_ card: TableCardUi) {
        guard !card.isText, !card.offline, card.files.isEmpty, card.fraction == nil else { return }
        dispatchAction("table_take_card", ["circle": card.circle, "key": card.key])
    }

    func copyTableText(_ card: TableCardUi) {
        UIPasteboard.general.string = card.isText ? card.text : card.name
        dispatchAction("table_set_message", ["circle": card.circle, "message": "已复制"])
    }

    func postTableFiles(_ urls: [URL], circle: String) {
        guard let first = urls.first else { return }
        postToTable(circle: circle, name: first.lastPathComponent, count: urls.count) { directory in
            try TableStaging.copy(urls, into: directory)
        }
    }

    func postTablePhotos(_ items: [PhotosPickerItem], circle: String) {
        postToTable(circle: circle, name: items.count > 1 ? "\(items.count) 张照片" : "照片", count: items.count) { directory in
            try await TableStaging.load(items, into: directory)
        }
    }

    /// Stages private copies, then publishes them as one card. The table shows progress meanwhile.
    private func postToTable(
        circle: String,
        name: String,
        count: Int,
        stage: @escaping @Sendable (URL) async throws -> [URL]
    ) {
        let requestId = UUID().uuidString
        dispatchAction("table_upload_start", [
            "circle": circle, "request_id": requestId, "name": name, "count": count,
        ])
        Task {
            let directory = TableStaging.root.appendingPathComponent(requestId, isDirectory: true)
            do {
                var fields = try await Task.detached(priority: .userInitiated) { () -> [String: Any] in
                    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
                    let files = try await stage(directory)
                    var fields = TableStaging.previewFields(for: files)
                    fields["paths"] = files.map(\.path)
                    return fields
                }.value
                fields["circle"] = circle
                fields["request_id"] = requestId
                if !dispatchAction("table_post_file", fields) {
                    try? FileManager.default.removeItem(at: directory)
                }
            } catch {
                try? FileManager.default.removeItem(at: directory)
                appendLog(level: "error", message: "读取要放入茶几的内容失败: \(error.localizedDescription)")
                dispatchAction("table_upload_fail", [
                    "request_id": requestId, "message": "读取文件失败，请重新选择",
                ])
            }
        }
    }

    /// Tells the share extension which tables exist, and publishes what it has collected.
    private func syncShareExtension() {
        guard foreground, snapshot.table.loaded, let outbox = shareOutbox else { return }
        let tables = ShareOutbox.Tables(
            active: snapshot.table.activeCircleId,
            items: snapshot.table.circles.map { ShareOutbox.Table(id: $0.id, title: $0.title) }
        )
        if tables != sharedTables {
            do {
                try outbox.writeTables(tables)
                sharedTables = tables
            } catch {
                appendLog(level: "error", message: "更新分享扩展的茶几列表失败: \(error.localizedDescription)")
            }
        }
    }

    private func publishSharedContent() {
        guard foreground, snapshot.table.loaded, let outbox = shareOutbox else { return }
        for entry in outbox.pending() where !publishingShares.contains(entry.directory) {
            let circle = entry.request.circle
            guard snapshot.table.circles.contains(where: { $0.id == circle }) else {
                outbox.remove(entry.directory)
                dispatchAction("table_set_message", ["message": "分享的内容未放入，原来的茶几已不存在"])
                continue
            }
            if let text = entry.request.text {
                let posted = dispatchAction("table_post_note", [
                    "circle": circle, "text": text, "request_id": entry.directory.lastPathComponent,
                ])
                if posted { outbox.remove(entry.directory) }
                continue
            }
            publishingShares.insert(entry.directory)
            let files = entry.files
            postToTable(circle: circle, name: files.first?.lastPathComponent ?? "文件", count: files.count) { directory in
                defer { outbox.remove(entry.directory) }
                return try TableStaging.move(files, into: directory)
            }
        }
    }

    // MARK: - App Update Check & TestFlight Prompt

    var availableRelease: AppReleaseInfo? {
        if case .available(let release) = updateState { return release }
        return nil
    }

    var hasUpdateNotice: Bool {
        guard let version = availableRelease?.version else { return false }
        return skippedUpdateVersion != version
    }

    private func scheduleInitialUpdateCheck() {
        guard !hasAutoCheckedUpdate else { return }
        hasAutoCheckedUpdate = true
        Task { [weak self] in
            try? await Task.sleep(nanoseconds: 1_500_000_000)
            await self?.checkForUpdates(manual: false)
        }
    }

    private func reportUpdate() {
        guard personalPort > 0 else { return }
        var info: [String: Any] = [
            "current": currentAppVersion,
            "channel": updateChannel,
            "installable": false,
            "at_ms": UInt64(reportedAt.timeIntervalSince1970 * 1000),
        ]
        switch updateState {
        case .idle: info["stage"] = "idle"
        case .checking: info["stage"] = "checking"
        case .upToDate: info["stage"] = "up_to_date"
        case .failed: info["stage"] = "failed"
        case .available(let release):
            info["stage"] = "available"
            info["available"] = release.version
        }
        dispatchAction("report_update", ["info": info])
    }

    func installUpdates(_ plan: UpdatePlanUi) {
        guard let data = try? JSONEncoder().encode(plan.targets),
              let targets = try? JSONSerialization.jsonObject(with: data) else { return }
        dispatchAction("install_updates", ["targets": targets])
    }

    func checkForUpdates(manual: Bool) async {
        if case .checking = updateState { return }
        updateState = .checking

        var request = URLRequest(url: Self.manifestURL)
        request.cachePolicy = .reloadIgnoringLocalCacheData
        request.timeoutInterval = 15
        request.setValue("Unbezel-iOS-Updater", forHTTPHeaderField: "User-Agent")

        do {
            let (data, response) = try await URLSession.shared.data(for: request)
            guard let http = response as? HTTPURLResponse else { throw URLError(.badServerResponse) }
            guard (200...299).contains(http.statusCode) else {
                throw NSError(
                    domain: "UnbezelUpdater",
                    code: http.statusCode,
                    userInfo: [NSLocalizedDescriptionKey: "服务器返回 HTTP \(http.statusCode)"]
                )
            }
            guard let obj = try JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let rawVersion = obj["version"] as? String else {
                throw NSError(
                    domain: "UnbezelUpdater",
                    code: -1,
                    userInfo: [NSLocalizedDescriptionKey: "更新清单格式无效"]
                )
            }

            updateChannel = obj["channel"] as? String ?? "stable"
            let latestVersion = Self.normalizeVersion(rawVersion)
            let pubDate = (obj["pub_date"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let notes = (obj["notes"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""

            if !latestVersion.isEmpty && Self.isNewerVersion(latestVersion, than: currentAppVersion) {
                let release = AppReleaseInfo(version: latestVersion, pubDate: pubDate, notes: notes)
                updateState = .available(release)
                appendLog(level: "info", message: "发现新版本 v\(latestVersion)（当前 v\(currentAppVersion)）")
                if manual { showUpdateSheet = true }
            } else {
                updateState = .upToDate
                if manual { appendLog(level: "info", message: "当前已是最新版本 v\(currentAppVersion)") }
            }
        } catch {
            let msg = error.localizedDescription.isEmpty ? "无法连接更新服务器" : error.localizedDescription
            updateState = .failed(msg)
            appendLog(level: "warn", message: "检查更新失败: \(msg)")
        }
    }

    func skipUpdate(version: String) {
        let normalized = Self.normalizeVersion(version)
        defaults.set(normalized, forKey: skippedUpdateVersionKey)
        skippedUpdateVersion = normalized
        showUpdateSheet = false
    }

    func openTestFlightForUpdate() {
        UIApplication.shared.open(Self.testFlightURL, options: [:]) { success in
            if !success {
                UIApplication.shared.open(Self.releasePageURL, options: [:], completionHandler: nil)
            }
        }
    }

    func openGitHubReleases() {
        UIApplication.shared.open(Self.releasePageURL, options: [:], completionHandler: nil)
    }

    private static func normalizeVersion(_ raw: String) -> String {
        var trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.hasPrefix("v") || trimmed.hasPrefix("V") { trimmed.removeFirst() }
        return trimmed
    }

    private static func isNewerVersion(_ latestRaw: String, than currentRaw: String) -> Bool {
        func parse(_ raw: String) -> ([Int], String)? {
            let clean = normalizeVersion(raw).split(separator: "+", maxSplits: 1).first.map(String.init) ?? ""
            guard !clean.isEmpty else { return nil }
            let dashParts = clean.split(separator: "-", maxSplits: 1)
            let coreStr = String(dashParts[0])
            let preStr = dashParts.count > 1 ? String(dashParts[1]) : ""
            let nums = coreStr.split(separator: ".").compactMap { Int($0) }
            guard !nums.isEmpty, nums.count == coreStr.split(separator: ".").count else { return nil }
            return (nums, preStr)
        }
        guard let latest = parse(latestRaw), let current = parse(currentRaw) else { return false }
        let count = max(latest.0.count, current.0.count)
        for i in 0..<count {
            let l = i < latest.0.count ? latest.0[i] : 0
            let c = i < current.0.count ? current.0[i] : 0
            if l != c { return l > c }
        }
        if latest.1.isEmpty && !current.1.isEmpty { return true }
        if !latest.1.isEmpty && current.1.isEmpty { return false }
        return latest.1 > current.1
    }

    // MARK: - Unified Rust Event Router

    private func handleCoreEvent(_ jsonStr: String) {
        let obj = UnbezelCoreBridge.parseJson(jsonStr)
        guard let type = obj["type"] as? String else { return }
        let eventEngineId = (obj["engine_id"] as? NSNumber)?.uint64Value ?? 0
        if eventEngineId > 0 && currentEngineId > 0 && eventEngineId != currentEngineId {
            return
        }

        switch type {
        case "ui_snapshot":
            if let snapObj = obj["snapshot"],
               let data = try? JSONSerialization.data(withJSONObject: snapObj),
               let decoded = try? JSONDecoder().decode(MobileUiSnapshot.self, from: data) {
                applySnapshot(decoded)
            }
        case "remote_frame":
            let route = (obj["route"] as? String) ?? ""
            let reqId = (obj["request_id"] as? NSNumber)?.uint64Value ?? 0
            let frameSeq = (obj["frame_seq"] as? NSNumber)?.uint64Value ?? 0
            let b64 = (obj["png_base64"] as? String) ?? ""
            let expectedEngineId = currentEngineId
            guard !route.isEmpty, frameSeq > 0 else { return }
            Task { [weak self] in
                let image: UIImage? = await Task.detached(priority: .userInitiated) {
                    guard !b64.isEmpty, let data = Data(base64Encoded: b64) else { return nil }
                    return UIImage(data: data)
                }.value
                guard let self, self.currentEngineId == expectedEngineId else { return }
                guard self.snapshot.remote.viewTarget == route,
                      self.snapshot.remote.requestSeq == reqId else { return }
                if let image {
                    self.remoteScreenshot = image
                    self.remoteScreenshotRoute = route
                    self.remoteScreenshotFrameSeq = frameSeq
                    self.remoteScreenshotIsUspLive = false
                    self.remoteScreenshotSessionId = 0
                    self.pendingUspFrame = nil
                    self.dispatchAction("confirm_remote_frame", [
                        "route": route,
                        "request_id": reqId,
                        "frame_seq": frameSeq,
                    ])
                } else {
                    self.clearRemoteImage()
                    self.dispatchAction("fail_remote_frame", [
                        "route": route,
                        "request_id": reqId,
                        "frame_seq": frameSeq,
                        "reason": "画面解码失败，请点击刷新重试",
                    ])
                }
            }
        case "clear_remote_frame":
            clearRemoteImage()
        case "table_preview":
            if let key = obj["key"] as? String,
               let b64 = obj["image_base64"] as? String,
               !key.isEmpty, !b64.isEmpty {
                let expectedEngineId = currentEngineId
                Task { [weak self] in
                    let image: UIImage? = await Task.detached(priority: .utility) {
                        guard let data = Data(base64Encoded: b64) else { return nil }
                        return UIImage(data: data)
                    }.value
                    guard let self, self.currentEngineId == expectedEngineId, let image else { return }
                    self.storeTablePreview(key: key, image: image)
                }
            }
        case "staged_cleanup":
            if let path = obj["path"] as? String {
                let dir = URL(fileURLWithPath: path).deletingLastPathComponent()
                if dir.deletingLastPathComponent().standardizedFileURL.path == TableStaging.root.standardizedFileURL.path,
                   UUID(uuidString: dir.lastPathComponent) != nil {
                    try? FileManager.default.removeItem(at: dir)
                }
            }
        case "listener":
            if let port = obj["port"] as? Int, (1...65535).contains(port) {
                personalPort = port
                advertisePersonal()
            }
        case "check_update":
            Task { await checkForUpdates(manual: false) }
        case "table_files_saved", "file_landed":
            // Rust incrementally updates `snapshot.files.received_files` with verified BLAKE3 hashes.
            break
        case "log":
            appendLog(
                level: (obj["level"] as? String) ?? "info",
                message: (obj["message"] as? String) ?? ""
            )
        case "notice":
            if let message = obj["message"] as? String, !message.isEmpty {
                showNotice(level: (obj["level"] as? String) ?? "info", message: message)
            }
        case "relay_uri_exported":
            if let uri = obj["uri"] as? String, !uri.isEmpty {
                PasteboardCoordinator.shared.writeLocal(text: uri, sensitive: true)
                showNotice(level: "ok", message: "已复制跨网配置链接")
                appendLog(level: "ok", message: "已复制跨网配置链接到本机剪贴板")
            }
        case "clipboard_write":
            if let text = obj["text"] as? String {
                let sensitive = (obj["sensitive"] as? Bool) ?? false
                let source = obj["source"] as? String
                let offerId = (obj["offer_id"] as? NSNumber)?.uint64Value ?? 0
                if foreground && UIApplication.shared.applicationState == .active {
                    pendingPasteboardWrite = nil
                    PasteboardCoordinator.shared.writeLocal(text: text, sensitive: sensitive)
                } else if snapshot.personal.joined && !snapshot.personal.blocked,
                          let source,
                          let matchedRoute = snapshot.personal.members.first(where: { $0.online && $0.peerId == source })?.route {
                    let now = Date()
                    let ttl: TimeInterval = sensitive ? 120 : 300
                    pendingPasteboardWrite = PendingPasteboardWrite(
                        text: text,
                        sensitive: sensitive,
                        receivedAt: now,
                        expiresAt: now.addingTimeInterval(ttl),
                        sourceDeviceId: source,
                        offerId: offerId,
                        sourceRoute: matchedRoute,
                        allowedFingerprints: Set(snapshot.personal.members.filter { !$0.paused }.map(\.fingerprint)),
                        baselineChangeCount: UIPasteboard.general.changeCount
                    )
                }
            }
        case "screenshot_request":
            let reqId = (obj["request_id"] as? NSNumber)?.uint64Value ?? 0
            let maxW = (obj["max_width"] as? NSNumber)?.uint32Value ?? 1080
            captureAppWindowForRemote(requestId: reqId, maxWidth: maxW)
        default:
            break
        }
    }

    private func captureAppWindowForRemote(requestId: UInt64, maxWidth: UInt32) {
        guard let scene = UIApplication.shared.connectedScenes
            .compactMap({ $0 as? UIWindowScene })
            .first(where: { $0.activationState == .foregroundActive }),
              let window = scene.windows.first(where: { $0.isKeyWindow }) ?? scene.windows.first
        else {
            bridge.completeScreenshot(
                requestId: requestId,
                pngData: nil,
                width: 0,
                height: 0,
                error: "Unbezel 不在前台，无法截取应用画面"
            )
            return
        }

        let bounds = window.bounds
        let maxW = CGFloat(max(maxWidth, 320))
        let targetScale: CGFloat = (bounds.width * window.screen.scale > maxW)
            ? maxW / max(bounds.width, 1)
            : window.screen.scale
        let format = UIGraphicsImageRendererFormat()
        format.scale = targetScale
        format.opaque = true

        let renderer = UIGraphicsImageRenderer(bounds: bounds, format: format)
        let img = renderer.image { _ in
            window.drawHierarchy(in: bounds, afterScreenUpdates: false)
        }
        guard let png = img.pngData() else {
            bridge.completeScreenshot(
                requestId: requestId,
                pngData: nil,
                width: 0,
                height: 0,
                error: "PNG 编码失败"
            )
            return
        }
        let outW = UInt32(img.size.width * img.scale)
        let outH = UInt32(img.size.height * img.scale)
        bridge.completeScreenshot(requestId: requestId, pngData: png, width: outW, height: outH, error: nil)
    }

    private func loadExistingInboxFilesAsync() {
        let dir = inboxDirURL
        Task { [weak self] in
            let items: [[String: Any]] = await Task.detached(priority: .utility) {
                guard let urls = FileManager.default.enumerator(
                    at: dir,
                    includingPropertiesForKeys: [.fileSizeKey, .contentModificationDateKey, .isRegularFileKey],
                    options: [.skipsHiddenFiles]
                ) else { return [] }
                let df = DateFormatter()
                df.dateFormat = "HH:mm:ss"
                return urls.compactMap { element -> (Date, [String: Any])? in
                    guard let url = element as? URL else { return nil }
                    guard !url.lastPathComponent.hasSuffix(".part") else { return nil }
                    let vals = try? url.resourceValues(forKeys: [.fileSizeKey, .contentModificationDateKey, .isRegularFileKey])
                    guard vals?.isRegularFile == true else { return nil }
                    let date = vals?.contentModificationDate ?? Date()
                    return (date, [
                        "name": url.lastPathComponent,
                        "saved_path": url.path,
                        "bytes": UInt64(vals?.fileSize ?? 0),
                        "blake3": "",
                        "time_text": df.string(from: date),
                    ])
                }
                .sorted { $0.0 > $1.0 }
                .map(\.1)
            }.value
            guard let self, !items.isEmpty else { return }
            self.dispatchAction("sync_received_files", ["files": items])
        }
    }

    func appendLog(level: String, message: String) {
        let ts = Self.timeFormatter.string(from: Date())
        logs.insert(LogEntry(timestamp: ts, level: level, message: message), at: 0)
        if logs.count > 200 {
            logs.removeLast(logs.count - 200)
        }
    }
}
