package com.yomage.unbezel

import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import org.json.JSONObject

internal val MobileJson = Json {
    ignoreUnknownKeys = true
    coerceInputValues = true
    encodeDefaults = true
}

@Serializable
data class MobileUiSnapshot(
    @SerialName("engine_id") val engineId: Long = 0L,
    @SerialName("snapshot_version") val snapshotVersion: Long = 0L,
    val fingerprint: String = "",
    @SerialName("notification_text") val notificationText: String = "共 1 台，1 台在线",
    val personal: PersonalUiSnapshot = PersonalUiSnapshot(),
    @SerialName("nearby_peers") val nearbyPeers: List<NearbyPeerUi> = emptyList(),
    val clipboard: ClipboardUiSnapshot = ClipboardUiSnapshot(),
    val files: FilesUiSnapshot = FilesUiSnapshot(),
    val remote: RemoteUiSnapshot = RemoteUiSnapshot(),
    val table: CoffeeTableUiSnapshot = CoffeeTableUiSnapshot(),
    val relay: RelayUiSnapshot = RelayUiSnapshot(),
    @SerialName("workspace_switcher") val workspaceSwitcher: List<WorkspaceSwitcherItemUi> = emptyList(),
    @SerialName("away_desktop_notifications_enabled") val awayDesktopNotificationsEnabled: Boolean = false,
)

@Serializable
data class RelayProbeUi(
    @SerialName("tls_ok") val tlsOk: Boolean = false,
    @SerialName("auth_ok") val authOk: Boolean = false,
    @SerialName("udp_ok") val udpOk: Boolean = false,
    @SerialName("tls_rtt_ms") val tlsRttMs: Double? = null,
    @SerialName("udp_rtt_ms") val udpRttMs: Double? = null,
    val error: String? = null,
)

@Serializable
data class RelayUiSnapshot(
    val enabled: Boolean = false,
    val mode: String = "custom",
    @SerialName("control_addr") val controlAddr: String = "",
    @SerialName("tls_sha256_pin") val tlsSha256Pin: String = "",
    @SerialName("node_name") val nodeName: String = "",
    @SerialName("has_token") val hasToken: Boolean = false,
    @SerialName("on_demand_only") val onDemandOnly: Boolean = true,
    @SerialName("sync_clipboard_over_wan") val syncClipboardOverWan: Boolean = false,
    @SerialName("auto_upgrade_lan") val autoUpgradeLan: Boolean = true,
    @SerialName("enable_p2p") val enableP2p: Boolean = true,
    val state: String = "disabled",
    @SerialName("status_label") val statusLabel: String = "未启用",
    @SerialName("tls_rtt_ms") val tlsRttMs: Double? = null,
    @SerialName("udp_rtt_ms") val udpRttMs: Double? = null,
    val error: String? = null,
    @SerialName("online_peer_count") val onlinePeerCount: Int = 0,
    val probing: Boolean = false,
    @SerialName("last_probe") val lastProbe: RelayProbeUi? = null,
)

@Serializable
data class WorkspaceSwitcherItemUi(
    val fingerprint: String = "",
    val route: String? = null,
    @SerialName("target_key") val targetKey: String = "",
    @SerialName("display_name") val displayName: String = "",
    @SerialName("platform_kind") val platformKind: String = "other",
    @SerialName("status_text") val statusText: String = "",
    @SerialName("connection_path_label") val connectionPathLabel: String = "",
    val online: Boolean = false,
    @SerialName("wan_reachable") val wanReachable: Boolean = false,
    @SerialName("screen_off") val screenOff: Boolean = false,
    val input: Boolean = false,
    val active: Boolean = false,
)

@Serializable
data class PersonalUiSnapshot(
    val joined: Boolean = false,
    val blocked: Boolean = false,
    val pairing: Boolean = false,
    val remaining: Int = 0,
    @SerialName("device_count_text") val deviceCountText: String = "共 1 台，1 台在线",
    @SerialName("can_share") val canShare: Boolean = false,
    val pending: PendingInvitationUi? = null,
    val updates: UpdatePlanUi? = null,
    val members: List<PersonalMemberUi> = emptyList(),
    @SerialName("online_targets") val onlineTargets: List<TargetOptionUi> = emptyList(),
    val message: String = "",
    @SerialName("remove_member_warning")
    val removeMemberWarning: String = "所有个人设备都将停止与它同步，已接收的本地文件会保留。离线设备会在重连后收到变更，再次加入需要重新配对。",
    @SerialName("leave_space_warning")
    val leaveSpaceWarning: String = "本机将停止同步，已接收的本地文件会保留。其他设备仍可互联，重新加入需要配对。",
)

@Serializable
data class PendingInvitationUi(
    val token: Long,
    val name: String,
    val code: String,
)

@Serializable
data class UpdateTargetUi(
    val fingerprint: String,
    val admission: String,
    val version: String,
    val channel: String,
    val generation: Long,
    val sequence: Long,
)

@Serializable
data class UpdatePlanUi(
    val summary: String,
    val details: String,
    val targets: List<UpdateTargetUi> = emptyList(),
    val found: Int = 0,
    val ready: Int = 0,
)

@Serializable
data class PersonalMemberUi(
    val fingerprint: String,
    val name: String,
    @SerialName("display_name") val displayName: String,
    val platform: String,
    @SerialName("platform_label") val platformLabel: String,
    @SerialName("platform_kind") val platformKind: String,
    val code: String,
    @SerialName("picker_label") val pickerLabel: String,
    @SerialName("status_text") val statusText: String,
    val paused: Boolean = false,
    val input: Boolean = false,
    val online: Boolean = false,
    val route: String? = null,
    @SerialName("peer_id") val peerId: String? = null,
    @SerialName("connection_path") val connectionPath: String = "",
    @SerialName("connection_path_label") val connectionPathLabel: String = "",
    @SerialName("rtt_ms") val rttMs: Double? = null,
    @SerialName("wan_reachable") val wanReachable: Boolean = false,
    @SerialName("wan_connecting") val wanConnecting: Boolean = false,
    @SerialName("wan_error") val wanError: String? = null,
    val reachable: Boolean = false,
    @SerialName("screen_off") val screenOff: Boolean = false,
    @SerialName("monitor_count") val monitorCount: Int = 1,
    val streaming: Boolean = false,
    @SerialName("view_action_label") val viewActionLabel: String = "进入画面",
    @SerialName("route_token") val routeToken: Long = 0L,
    @SerialName("screen_locked") val screenLocked: Boolean = false,
    @SerialName("wol_supported") val wolSupported: Boolean = false,
)

@Serializable
data class TargetOptionUi(
    val route: String,
    val label: String,
    val input: Boolean = false,
)

@Serializable
data class NearbyPeerUi(
    val id: String,
    val name: String,
    @SerialName("display_name") val displayName: String,
    val platform: String,
    @SerialName("platform_label") val platformLabel: String,
    @SerialName("platform_kind") val platformKind: String,
    val subtitle: String,
    val fingerprint: String,
    val addr: String,
    @SerialName("can_pair") val canPair: Boolean = false,
)

@Serializable
data class ClipboardUiSnapshot(
    @SerialName("status_text") val statusText: String = "等待连接后同步",
    @SerialName("last_remote_text") val lastRemoteText: String = "",
    @SerialName("can_share") val canShare: Boolean = false,
    @SerialName("can_pull_text") val canPullText: Boolean = false,
    val token: String? = null,
)

@Serializable
data class FilesUiSnapshot(
    @SerialName("file_target") val fileTarget: String? = null,
    @SerialName("file_target_label") val fileTargetLabel: String = "暂无在线设备",
    @SerialName("can_send_file") val canSendFile: Boolean = false,
    @SerialName("parked_items") val parkedItems: List<ParkedShelfUi> = emptyList(),
    @SerialName("received_files") val receivedFiles: List<ReceivedFileUi> = emptyList(),
)

@Serializable
data class ParkedShelfUi(
    @SerialName("payload_id") val payloadId: Long,
    val source: String,
    val summary: String,
    @SerialName("total_bytes") val totalBytes: Long,
    @SerialName("size_text") val sizeText: String,
    @SerialName("file_count") val fileCount: Int = 1,
    @SerialName("received_count") val receivedCount: Int = 0,
    val receiving: Boolean = false,
    val expired: Boolean = false,
    val error: String? = null,
    val subtitle: String = "",
    @SerialName("action_label") val actionLabel: String = "接收",
    @SerialName("can_act") val canAct: Boolean = true,
)

@Serializable
data class ReceivedFileUi(
    val name: String,
    @SerialName("saved_path") val savedPath: String,
    val bytes: Long,
    @SerialName("size_text") val sizeText: String = "",
    val blake3: String = "",
    @SerialName("time_text") val timeText: String = "",
)

@Serializable
data class RemoteDisplayUi(
    val index: Int = 0,
    val name: String = "",
    val width: Int = 0,
    val height: Int = 0,
    val x: Int = 0,
    val y: Int = 0,
    @SerialName("is_primary") val isPrimary: Boolean = false,
    @SerialName("scale_factor") val scaleFactor: Float = 1f,
)

@Serializable
data class RemoteStreamUiSnapshot(
    val active: Boolean = false,
    @SerialName("session_id") val sessionId: Long = 0L,
    val connecting: Boolean = false,
    val waking: Boolean = false,
    @SerialName("transition_label") val transitionLabel: String = "",
    val width: Int = 0,
    val height: Int = 0,
    val fps: Float = 0f,
    @SerialName("rtt_ms") val rttMs: Float = 0f,
    @SerialName("bitrate_kbps") val bitrateKbps: Int = 0,
    val transport: String = "",
    val mode: String = "hybrid",
    val codec: String = "",
    @SerialName("display_index") val displayIndex: Int = 0,
    @SerialName("audio_supported") val audioSupported: Boolean = true,
    @SerialName("audio_active") val audioActive: Boolean = false,
    @SerialName("audio_muted") val audioMuted: Boolean = true,
    @SerialName("adaptive_resolution") val adaptiveResolution: Boolean = false,
    @SerialName("pointer_mode") val pointerMode: String = "trackpad",
)

@Serializable
data class RemoteUiSnapshot(
    @SerialName("view_target") val viewTarget: String? = null,
    @SerialName("view_target_label") val viewTargetLabel: String = "暂无在线设备",
    @SerialName("can_preview") val canPreview: Boolean = false,
    @SerialName("view_only") val viewOnly: Boolean = false,
    val interactive: Boolean = false,
    @SerialName("access_hint") val accessHint: String = "对方允许远端操控后，可轻点画面进行操作。",
    @SerialName("is_loading") val isLoading: Boolean = false,
    @SerialName("has_frame") val hasFrame: Boolean = false,
    val error: String? = null,
    @SerialName("logical_width") val logicalWidth: Float = 0f,
    @SerialName("logical_height") val logicalHeight: Float = 0f,
    @SerialName("frame_seq") val frameSeq: Long = 0L,
    @SerialName("request_seq") val requestSeq: Long = 0L,
    @SerialName("control_status_label") val controlStatusLabel: String = "仅查看",
    @SerialName("view_target_fingerprint") val viewTargetFingerprint: String? = null,
    @SerialName("target_screen_off") val targetScreenOff: Boolean = false,
    @SerialName("monitor_count") val monitorCount: Int = 1,
    val displays: List<RemoteDisplayUi> = emptyList(),
    @SerialName("route_token") val routeToken: Long = 0L,
    @SerialName("screen_locked") val screenLocked: Boolean = false,
    @SerialName("privacy_curtain_active") val privacyCurtainActive: Boolean = false,
    @SerialName("privacy_mask_display") val privacyMaskDisplay: Boolean = false,
    @SerialName("privacy_lock_on_disconnect") val privacyLockOnDisconnect: Boolean = false,
    @SerialName("privacy_curtain_supported") val privacyCurtainSupported: Boolean = false,
    @SerialName("user_view_only") val userViewOnly: Boolean = false,
    @SerialName("control_holder_label") val controlHolderLabel: String? = null,
    @SerialName("input_feedback") val inputFeedback: String? = null,
    val stream: RemoteStreamUiSnapshot = RemoteStreamUiSnapshot(),
)

@Serializable
data class CoffeeTableUiSnapshot(
    val loaded: Boolean = false,
    @SerialName("unread_total") val unreadTotal: Int = 0,
    val circles: List<TableCircleUi> = emptyList(),
    @SerialName("active_circle_id") val activeCircleId: String = "",
    @SerialName("active_circle_title") val activeCircleTitle: String = "共享茶几",
    @SerialName("can_switch_circle") val canSwitchCircle: Boolean = false,
    val ready: Boolean = false,
    val manages: Boolean = false,
    @SerialName("has_online_files") val hasOnlineFiles: Boolean = false,
    @SerialName("empty_title") val emptyTitle: String = "暂无茶几",
    @SerialName("empty_subtitle") val emptySubtitle: String = "在本机新建茶几，或接受附近的邀请",
    @SerialName("footer_hint") val footerHint: String = "茶几成员可见 · 原件由发布设备提供",
    val message: String = "",
    val invitation: TableInvitationUi? = null,
    val members: List<TablePartyUi> = emptyList(),
    @SerialName("invite_candidates") val inviteCandidates: List<InviteCandidateUi> = emptyList(),
    val cards: List<TableCardUi> = emptyList(),
    val uploads: List<TableUploadUi> = emptyList(),
    @SerialName("all_preview_keys") val allPreviewKeys: List<String> = emptyList(),
)

@Serializable
data class TableCircleUi(
    val id: String,
    val title: String,
    val unread: Int = 0,
)

@Serializable
data class TableUploadUi(
    val id: String,
    val circle: String,
    val name: String,
    val count: Int = 1,
    @SerialName("status_text") val statusText: String = "",
)

@Serializable
data class TableInvitationUi(
    val token: String,
    val name: String,
    val code: String,
    val title: String,
)

@Serializable
data class TablePartyUi(
    val id: String,
    val circle: String,
    val label: String,
    @SerialName("display_label") val displayLabel: String,
    val mine: Boolean = false,
    @SerialName("can_remove") val canRemove: Boolean = false,
)

@Serializable
data class InviteCandidateUi(
    val id: String,
    val name: String,
    @SerialName("display_name") val displayName: String,
    val fingerprint: String,
    val addr: String,
    val label: String,
)

@Serializable
data class TableCardUi(
    val key: String,
    /** `note`, `link`, `image`, `file` or `files`. */
    val kind: String = "file",
    val link: String = "",
    val fresh: Boolean = false,
    val selectable: Boolean = false,
    @SerialName("auto_fetch") val autoFetch: Boolean = false,
    val circle: String,
    val name: String,
    val owner: String,
    val text: String = "",
    val note: String = "",
    val size: Long = 0L,
    @SerialName("size_text") val sizeText: String = "",
    val count: Int = 1,
    @SerialName("meta_text") val metaText: String = "",
    val mine: Boolean = false,
    val online: Boolean = true,
    val offline: Boolean = false,
    @SerialName("has_preview") val hasPreview: Boolean = false,
    @SerialName("spatial_x") val spatialX: Float = 16f,
    @SerialName("spatial_y") val spatialY: Float = 16f,
    val layer: Long = 0L,
    val fraction: Double? = null,
    val rate: Long = 0L,
    @SerialName("progress_text") val progressText: String? = null,
    val failed: Boolean = false,
    val files: List<String> = emptyList(),
    @SerialName("status_label") val statusLabel: String = "",
    @SerialName("primary_action_label") val primaryActionLabel: String = "",
)

/** Typed dispatcher for Rust `unbezel_mobile::MobileAction` commands. */
object MobileActions {
    private fun toJsonElement(value: Any?): JsonElement = when (value) {
        null -> JsonNull
        is JsonElement -> value
        is Boolean -> JsonPrimitive(value)
        is Number -> JsonPrimitive(value)
        is String -> JsonPrimitive(value)
        is List<*> -> JsonArray(value.map { toJsonElement(it) })
        is Map<*, *> -> JsonObject(value.entries.associate { (k, v) -> k.toString() to toJsonElement(v) })
        else -> JsonPrimitive(value.toString())
    }

    private fun dispatch(action: String, vararg fields: Pair<String, Any?>): Boolean {
        val payload = buildJsonObject {
            put("action", JsonPrimitive(action))
            for ((k, v) in fields) put(k, toJsonElement(v))
        }.toString()
        val raw = runCatching { UnbezelNative.nativeDispatchAction(payload) }.getOrNull() ?: return false
        val res = runCatching { JSONObject(raw) }.getOrNull() ?: return false
        if (res.optBoolean("ok")) return true
        val err = res.optString("error", "")
        if (err.isNotBlank() && err != "engine not initialized") {
            UnbezelState.emitNotice("error", err)
        }
        return false
    }

    fun refresh(): Boolean = dispatch("refresh")

    fun setNearbyPeers(peers: List<DiscoveredDesktopPeer>): Boolean {
        val list = peers.map { p ->
            mapOf(
                "id" to p.id,
                "name" to p.name,
                "platform" to p.platform,
                "fingerprint" to p.fingerprint,
                "addr" to p.addr,
                "supports_tables" to p.supportsTables,
            )
        }
        return dispatch("set_nearby_peers", "peers" to list)
    }

    fun pairPeer(id: String, code: String, addr: String): Boolean =
        dispatch("pair_peer", "id" to id, "code" to code, "addr" to addr)

    fun respondPair(token: Long, accept: Boolean): Boolean =
        dispatch("respond_pair", "token" to token, "accept" to accept)

    fun pauseMember(fingerprint: String, paused: Boolean): Boolean =
        dispatch("pause_member", "fingerprint" to fingerprint, "paused" to paused)

    fun removeMember(fingerprint: String): Boolean =
        dispatch("remove_member", "fingerprint" to fingerprint)

    fun leaveSpace(): Boolean = dispatch("leave_space")

    fun retrySpace(): Boolean = dispatch("retry_space")

    fun reportUpdate(info: Map<String, Any?>): Boolean =
        dispatch("report_update", "info" to info)

    fun installUpdates(targets: List<UpdateTargetUi>): Boolean {
        val rawTargets = MobileJson.encodeToJsonElement(
            ListSerializer(UpdateTargetUi.serializer()),
            targets,
        )
        return dispatch("install_updates", "targets" to rawTargets)
    }

    fun selectFileTarget(route: String?): Boolean =
        dispatch("select_file_target", "route" to route)

    fun selectViewTarget(route: String?): Boolean =
        dispatch("select_view_target", "route" to route)

    fun sendFile(expectedTarget: String, path: String): Boolean =
        dispatch("send_file", "expected_target" to expectedTarget, "path" to path)

    fun takeShelf(payloadId: Long): Boolean =
        dispatch("take_shelf", "payload_id" to payloadId)

    fun dismissShelf(payloadId: Long): Boolean =
        dispatch("dismiss_shelf", "payload_id" to payloadId)

    fun syncReceivedFiles(files: List<Map<String, Any?>>): Boolean =
        dispatch("sync_received_files", "files" to files)

    fun pullClipboard(): Boolean = dispatch("pull_clipboard")

    fun reportClipboardPush(ok: Boolean, charCount: Int): Boolean =
        dispatch("report_clipboard_push", "ok" to ok, "char_count" to charCount)

    fun requestScreenshot(): Boolean = dispatch("request_screenshot")

    fun confirmRemoteFrame(route: String, requestId: Long, frameSeq: Long): Boolean =
        dispatch(
            "confirm_remote_frame",
            "route" to route,
            "request_id" to requestId,
            "frame_seq" to frameSeq,
        )

    fun failRemoteFrame(route: String, requestId: Long, frameSeq: Long, reason: String): Boolean =
        dispatch(
            "fail_remote_frame",
            "route" to route,
            "request_id" to requestId,
            "frame_seq" to frameSeq,
            "reason" to reason,
        )

    fun remoteClick(
        expectedRoute: String,
        frameSeq: Long,
        normalizedX: Float,
        normalizedY: Float,
        button: Int,
        count: Int = 1,
    ): Boolean = dispatch(
        "remote_click",
        "expected_route" to expectedRoute,
        "frame_seq" to frameSeq,
        "normalized_x" to normalizedX,
        "normalized_y" to normalizedY,
        "button" to button,
        "count" to count,
    )

    fun remoteScroll(expectedRoute: String, frameSeq: Long, dx: Float, dy: Float): Boolean =
        dispatch(
            "remote_scroll",
            "expected_route" to expectedRoute,
            "frame_seq" to frameSeq,
            "dx" to dx,
            "dy" to dy,
        )

    fun remoteTypeText(expectedRoute: String, frameSeq: Long, text: String): Boolean =
        dispatch(
            "remote_type_text",
            "expected_route" to expectedRoute,
            "frame_seq" to frameSeq,
            "text" to text,
        )

    fun saveRelayConfig(
        enabled: Boolean,
        mode: String = "custom",
        controlAddr: String = "",
        tlsSha256Pin: String = "",
        nodeName: String = "",
        bearerToken: String? = null,
        clearToken: Boolean = false,
        onDemandOnly: Boolean = true,
        syncClipboardOverWan: Boolean = false,
        autoUpgradeLan: Boolean = true,
        enableP2p: Boolean = true,
    ): Boolean = dispatch(
        "save_relay_config",
        "enabled" to enabled,
        "mode" to mode,
        "control_addr" to controlAddr,
        "tls_sha256_pin" to tlsSha256Pin,
        "node_name" to nodeName,
        "bearer_token" to bearerToken,
        "clear_token" to clearToken,
        "on_demand_only" to onDemandOnly,
        "sync_clipboard_over_wan" to syncClipboardOverWan,
        "auto_upgrade_lan" to autoUpgradeLan,
        "enable_p2p" to enableP2p,
    )

    fun importRelayUri(uri: String): Boolean = dispatch("import_relay_uri", "uri" to uri)

    fun exportRelayUri(): Boolean = dispatch("export_relay_uri")

    fun testRelayConnection(
        controlAddr: String? = null,
        tlsSha256Pin: String? = null,
        bearerToken: String? = null,
    ): Boolean = dispatch(
        "test_relay_connection",
        "control_addr" to controlAddr,
        "tls_sha256_pin" to tlsSha256Pin,
        "bearer_token" to bearerToken,
    )

    fun connectWanPeer(fingerprint: String, openStream: Boolean = true): Boolean =
        dispatch("connect_wan_peer", "fingerprint" to fingerprint, "open_stream" to openStream)

    fun startRemoteStream(
        route: String? = null,
        mode: String? = null,
        maxWidth: Int? = null,
        targetFps: Int? = null,
        displayIndex: Int? = null,
        enableAudio: Boolean? = null,
    ): Boolean = dispatch(
        "start_remote_stream",
        "route" to route,
        "mode" to mode,
        "max_width" to maxWidth,
        "target_fps" to targetFps,
        "display_index" to displayIndex,
        "enable_audio" to enableAudio,
    )

    fun stopRemoteStream(): Boolean = dispatch("stop_remote_stream")

    fun setStreamAudioMuted(muted: Boolean): Boolean =
        dispatch("set_stream_audio_muted", "muted" to muted)

    fun setAdaptiveDisplay(
        enabled: Boolean,
        width: Int = 0,
        height: Int = 0,
        scaleFactor: Float = 1f,
        displayIndex: Int = 0,
    ): Boolean = dispatch(
        "set_adaptive_display",
        "enabled" to enabled,
        "width" to width,
        "height" to height,
        "scale_factor" to scaleFactor,
        "display_index" to displayIndex,
    )

    fun wakeRemoteDisplay(target: String? = null, openStream: Boolean = true): Boolean =
        dispatch("wake_remote_display", "target" to target, "open_stream" to openStream)

    fun switchWorkspaceTarget(
        target: String,
        mode: String? = null,
        maxWidth: Int? = null,
        targetFps: Int? = null,
        displayIndex: Int? = null,
        enableAudio: Boolean? = null,
    ): Boolean = dispatch(
        "switch_workspace_target",
        "target" to target,
        "mode" to mode,
        "max_width" to maxWidth,
        "target_fps" to targetFps,
        "display_index" to displayIndex,
        "enable_audio" to enableAudio,
    )

    fun setPointerMode(mode: String): Boolean = dispatch("set_pointer_mode", "mode" to mode)

    fun setRemoteControl(route: String?, keyboardCapture: Boolean): Boolean =
        dispatch("set_remote_control", "route" to route, "keyboard_capture" to keyboardCapture)

    fun remoteHotkey(route: String, modifiers: List<String>, key: String): Boolean =
        dispatch("remote_hotkey", "route" to route, "modifiers" to modifiers, "key" to key)

    fun remoteReleaseAllInput(): Boolean = dispatch("remote_release_all_input")

    fun setRemotePrivacyCurtain(maskDisplay: Boolean, lockOnDisconnect: Boolean): Boolean =
        dispatch(
            "set_remote_privacy_curtain",
            "mask_display" to maskDisplay,
            "lock_on_disconnect" to lockOnDisconnect,
        )

    fun setRemoteViewOnly(viewOnly: Boolean): Boolean =
        dispatch("set_remote_view_only", "view_only" to viewOnly)

    fun setRemoteAudioMuted(muted: Boolean): Boolean =
        dispatch("set_remote_audio_muted", "muted" to muted)

    fun setAppForeground(foreground: Boolean): Boolean =
        dispatch("set_app_foreground", "foreground" to foreground)

    fun notifyNetworkChanged(interfaceEpoch: Long): Boolean =
        dispatch("notify_network_changed", "interface_epoch" to interfaceEpoch)

    fun sendWakeOnLan(peerId: String): Boolean =
        dispatch("send_wake_on_lan", "peer_id" to peerId)

    fun setAwayDesktopNotifications(enabled: Boolean): Boolean =
        dispatch("set_away_desktop_notifications", "enabled" to enabled)

    fun sendRemoteInputText(text: String): Boolean =
        dispatch("send_remote_input_text", "text" to text)

    fun tableSelectCircle(circleId: String): Boolean =
        dispatch("table_select_circle", "circle_id" to circleId)

    fun tableRefresh(): Boolean = dispatch("table_refresh")

    fun tableCreate(name: String): Boolean = dispatch("table_create", "name" to name)

    fun tableInvite(circle: String, code: String, addr: String): Boolean =
        dispatch("table_invite", "circle" to circle, "code" to code, "addr" to addr)

    fun tableRespondInvite(token: String, accept: Boolean): Boolean =
        dispatch("table_respond_invite", "token" to token, "accept" to accept)

    fun tableLeaveParty(circle: String, party: String): Boolean =
        dispatch("table_leave_party", "circle" to circle, "party" to party)

    fun tablePostNote(circle: String, text: String, requestId: String): Boolean =
        dispatch("table_post_note", "circle" to circle, "text" to text, "request_id" to requestId)

    fun tableUploadStart(circle: String, requestId: String, name: String, count: Int): Boolean =
        dispatch(
            "table_upload_start",
            "circle" to circle,
            "request_id" to requestId,
            "name" to name,
            "count" to count,
        )

    fun tableUploadFail(requestId: String, message: String): Boolean =
        dispatch("table_upload_fail", "request_id" to requestId, "message" to message)

    fun tablePostFiles(
        circle: String,
        paths: List<String>,
        requestId: String,
        width: Int? = null,
        height: Int? = null,
        rgba: String? = null,
    ): Boolean = dispatch(
        "table_post_file",
        "circle" to circle,
        "paths" to paths,
        "request_id" to requestId,
        "width" to width,
        "height" to height,
        "rgba" to rgba,
    )

    fun tableTakeCard(circle: String, key: String): Boolean =
        dispatch("table_take_card", "circle" to circle, "key" to key)

    fun tableRecallCard(circle: String, key: String): Boolean =
        dispatch("table_recall_card", "circle" to circle, "key" to key)

    fun tableMoveCard(circle: String, key: String, x: Float, y: Float): Boolean =
        dispatch("table_move_card", "circle" to circle, "key" to key, "x" to x, "y" to y)

    fun tableArrange(circle: String): Boolean = dispatch("table_arrange", "circle" to circle)

    /** [done] also clears the "new" marks, for when the user leaves the table. */
    fun tableMarkSeen(circle: String, done: Boolean): Boolean =
        dispatch("table_mark_seen", "circle" to circle, "done" to done)

    fun tableSetMessage(circle: String?, message: String): Boolean =
        dispatch("table_set_message", "circle" to circle, "message" to message)

    fun tablePreviewEvicted(keys: List<String>): Boolean =
        if (keys.isEmpty()) true else dispatch("table_preview_evicted", "keys" to keys)
}
