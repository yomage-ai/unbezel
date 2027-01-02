package com.yomage.unbezel

import android.graphics.Bitmap
import android.os.Handler
import android.os.Looper
import android.util.Log
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.atomic.AtomicLong

data class DiscoveredDesktopPeer(
    val id: String,
    val name: String,
    val platform: String,
    val fingerprint: String,
    val addr: String,
    val supportsTables: Boolean = false
)

data class LogEntryItem(
    val timestamp: String,
    val level: String,
    val message: String
)

data class UiNotice(
    val seq: Long,
    val level: String,
    val message: String
)

data class LocalDeviceInfo(
    val deviceId: String = "",
    val deviceName: String = "",
    val lanIp: String = "",
    val displaySummary: String = "",
    val fingerprint: String = "",
)

data class RemoteScreenshotFrame(
    val bitmap: Bitmap,
    val route: String,
    val frameSeq: Long,
    val isUspLive: Boolean = false,
    val logicalWidth: Int = 0,
    val logicalHeight: Int = 0,
    val sessionId: Long = 0L,
)

/** Lightweight hardware cursor metadata queried via [UnbezelNative.nativeGetLatestCursor]. */
data class RemoteCursorMeta(
    val x: Float = 0f,
    val y: Float = 0f,
    val visible: Boolean = false,
    val shapeIdLo: Long = 0L,
)

/**
 * Reactive state holder bridging Rust `MobileUiSnapshot` + Android native services to Jetpack Compose.
 */
object UnbezelState {
    private const val MAX_TABLE_PREVIEWS = 64
    private val mainHandler = Handler(Looper.getMainLooper())
    private val listeners = CopyOnWriteArrayList<() -> Unit>()
    private val timeFmt = SimpleDateFormat("HH:mm:ss", Locale.US)
    private val noticeSeq = AtomicLong(0)

    private val _snapshot = MutableStateFlow(MobileUiSnapshot())
    val snapshot: StateFlow<MobileUiSnapshot> = _snapshot.asStateFlow()

    private val _deviceInfo = MutableStateFlow(LocalDeviceInfo())
    val deviceInfo: StateFlow<LocalDeviceInfo> = _deviceInfo.asStateFlow()

    private val _remoteScreenshot = MutableStateFlow<RemoteScreenshotFrame?>(null)
    val remoteScreenshot: StateFlow<RemoteScreenshotFrame?> = _remoteScreenshot.asStateFlow()

    private val _videoSurfaceAttached = MutableStateFlow(false)
    val videoSurfaceAttached: StateFlow<Boolean> = _videoSurfaceAttached.asStateFlow()

    private val _tablePreviews = MutableStateFlow<Map<String, Bitmap>>(emptyMap())
    val tablePreviews: StateFlow<Map<String, Bitmap>> = _tablePreviews.asStateFlow()

    private val _logs = MutableStateFlow<List<LogEntryItem>>(emptyList())
    val logs: StateFlow<List<LogEntryItem>> = _logs.asStateFlow()

    private val _accessibilityConnected = MutableStateFlow(false)
    val accessibilityConnectedFlow: StateFlow<Boolean> = _accessibilityConnected.asStateFlow()

    private val _notificationListenerConnected = MutableStateFlow(false)
    val notificationListenerConnectedFlow: StateFlow<Boolean> = _notificationListenerConnected.asStateFlow()

    private val _otpClipboardOverride = MutableStateFlow<String?>(null)
    val otpClipboardOverride: StateFlow<String?> = _otpClipboardOverride.asStateFlow()

    private val _notices = MutableSharedFlow<UiNotice>(extraBufferCapacity = 32)
    val notices: SharedFlow<UiNotice> = _notices.asSharedFlow()

    val discoveredPeers = LinkedHashMap<String, DiscoveredDesktopPeer>()
    private val logBuffer = ArrayDeque<LogEntryItem>(150)

    /** True while [MainActivity] is visible. New table content is then shown in place. */
    @Volatile
    var appVisible = false

    val isConnected: Boolean
        get() = _snapshot.value.personal.canShare

    var localDeviceId: String
        get() = _deviceInfo.value.deviceId
        set(value) { _deviceInfo.update { it.copy(deviceId = value) } }

    var localDeviceName: String
        get() = _deviceInfo.value.deviceName
        set(value) { _deviceInfo.update { it.copy(deviceName = value) } }

    var lanIp: String
        get() = _deviceInfo.value.lanIp
        set(value) { _deviceInfo.update { it.copy(lanIp = value) } }

    var displaySummary: String
        get() = _deviceInfo.value.displaySummary
        set(value) { _deviceInfo.update { it.copy(displaySummary = value) } }

    var fingerprint: String
        get() = _deviceInfo.value.fingerprint
        set(value) { _deviceInfo.update { it.copy(fingerprint = value) } }

    var accessibilityConnected: Boolean
        get() = _accessibilityConnected.value
        set(value) { _accessibilityConnected.value = value }

    var notificationListenerConnected: Boolean
        get() = _notificationListenerConnected.value
        set(value) { _notificationListenerConnected.value = value }

    /** Allows background SMS OTP manager to surface status without racing Rust snapshot updates. */
    var clipboardStatus: String
        get() = _otpClipboardOverride.value ?: _snapshot.value.clipboard.statusText
        set(value) { _otpClipboardOverride.value = value }

    /**
     * Applies an authoritative Rust snapshot, enforcing strict `(engineId, snapshotVersion)`
     * monotonicity and pruning stale preview/screenshot caches.
     */
    fun updateSnapshot(next: MobileUiSnapshot): Boolean {
        val prev = _snapshot.value
        if (next.engineId > 0L && prev.engineId > 0L) {
            if (next.engineId < prev.engineId) return false
            if (next.engineId == prev.engineId && next.snapshotVersion < prev.snapshotVersion) return false
        } else if (next.engineId == prev.engineId && next.snapshotVersion > 0L && next.snapshotVersion < prev.snapshotVersion) {
            return false
        }

        if (next.clipboard.statusText != prev.clipboard.statusText) {
            _otpClipboardOverride.value = null
        }
        val sourceFiles = if (next.engineId > prev.engineId &&
            next.snapshotVersion <= 1L &&
            next.files.receivedFiles.isEmpty() &&
            prev.files.receivedFiles.isNotEmpty()
        ) {
            prev.files.receivedFiles
        } else {
            next.files.receivedFiles
        }
        val enrichedFiles = sourceFiles.map { f ->
            if (f.timeText.isNotEmpty()) f
            else {
                val existing = prev.files.receivedFiles.find { it.savedPath == f.savedPath }
                val ts = existing?.timeText?.takeIf { it.isNotEmpty() }
                    ?: synchronized(timeFmt) { timeFmt.format(Date()) }
                f.copy(timeText = ts)
            }
        }
        val patched = next.copy(files = next.files.copy(receivedFiles = enrichedFiles))
        _snapshot.value = patched
        if (patched.fingerprint.isNotEmpty() && _deviceInfo.value.fingerprint != patched.fingerprint) {
            _deviceInfo.update { it.copy(fingerprint = patched.fingerprint) }
        }

        // Drop decoded remote frame if target/session changed or Rust cleared both PNG & USP stream frames.
        val currentFrame = _remoteScreenshot.value
        val streamBusy = patched.remote.stream.active || patched.remote.stream.connecting || patched.remote.stream.waking
        val sessionMismatch = currentFrame != null &&
            currentFrame.isUspLive &&
            patched.remote.stream.sessionId > 0L &&
            currentFrame.sessionId > 0L &&
            currentFrame.sessionId != patched.remote.stream.sessionId
        if (currentFrame != null && (patched.remote.viewTarget != currentFrame.route || sessionMismatch)) {
            _remoteScreenshot.value = null
        } else if (!patched.remote.hasFrame && !patched.remote.isLoading && !streamBusy) {
            _remoteScreenshot.value = null
        }

        // Prune Coffee Table previews for recalled/removed cards or exited circles.
        val validKeys = patched.table.allPreviewKeys.toHashSet()
        _tablePreviews.update { current ->
            if (current.keys.all { it in validKeys }) current
            else current.filterKeys { it in validKeys }
        }

        notifyChanged()
        return true
    }

    fun resetRuntimeSnapshot(preserveReceivedFiles: Boolean = true) {
        val prev = _snapshot.value
        val keptFiles = if (preserveReceivedFiles) prev.files.receivedFiles else emptyList()
        _snapshot.value = MobileUiSnapshot(
            engineId = prev.engineId,
            snapshotVersion = 0L,
            fingerprint = _deviceInfo.value.fingerprint,
            files = FilesUiSnapshot(receivedFiles = keptFiles),
        )
        _remoteScreenshot.value = null
        _tablePreviews.value = emptyMap()
        _otpClipboardOverride.value = null
        notifyChanged()
    }

    fun setRemoteScreenshot(frame: RemoteScreenshotFrame?) {
        _remoteScreenshot.value = frame
    }

    fun setVideoSurfaceAttached(attached: Boolean) {
        _videoSurfaceAttached.value = attached
    }

    /**
     * Reads the latest lightweight hardware cursor metadata directly from Rust without copying
     * any cursor bitmap across JNI. Returns `null` when no active stream cursor is available.
     */
    fun getLatestCursorMeta(): RemoteCursorMeta? {
        val out = FloatArray(4)
        val ok = runCatching { UnbezelNative.nativeGetLatestCursor(out) }.getOrDefault(false)
        if (!ok) return null
        return RemoteCursorMeta(
            x = out[0],
            y = out[1],
            visible = out[2] >= 0.5f,
            shapeIdLo = out[3].toLong(),
        )
    }

    /** Safe zero-copy JNI wrapper for updating the GPU viewport zoom/pan & 2.2x loupe uniforms. */
    fun setViewportTransform(
        zoom: Float,
        panX: Float,
        panY: Float,
        magnifierActive: Boolean = false,
        magnifierX: Float = 0.5f,
        magnifierY: Float = 0.5f,
        magnifierZoom: Float = 2.2f,
    ) {
        runCatching {
            UnbezelNative.nativeSetViewportTransform(
                zoom = zoom,
                panX = panX,
                panY = panY,
                magnifierActive = magnifierActive,
                magnifierX = magnifierX,
                magnifierY = magnifierY,
                magnifierZoom = magnifierZoom,
            )
        }
    }

    /** Safe zero-copy JNI wrapper feeding Choreographer hardware VBlank lead time (`deltaUs`) and period to Rust VSync PLL. */
    fun reportVblank(deltaUs: Long, periodUs: Long) {
        runCatching { UnbezelNative.nativeReportVblank(deltaUs, periodUs) }
    }

    /** Safe zero-copy JNI wrapper engaging or releasing UU-style relative pointer lock. */
    fun setRelativeLock(routeToken: Long, locked: Boolean) {
        runCatching { UnbezelNative.nativeSetRelativeLock(routeToken, locked) }
    }

    /** Safe zero-copy JNI wrapper emitting relative pointer deltas addressed by numeric token. */
    fun sendPointerDelta(routeToken: Long, dx: Float, dy: Float) {
        runCatching { UnbezelNative.nativeSendPointerDelta(routeToken, dx, dy) }
    }

    /** Safe zero-copy JNI wrapper emitting relative mouse button state addressed by numeric token. */
    fun sendRelativeMouseButton(routeToken: Long, button: Int, down: Boolean) {
        runCatching { UnbezelNative.nativeSendRelativeMouseButton(routeToken, button, down) }
    }

    /** Safe zero-copy JNI wrapper emitting relative two-finger scroll addressed by numeric token. */
    fun sendRelativeScroll(routeToken: Long, dx: Float, dy: Float) {
        runCatching { UnbezelNative.nativeSendRelativeScroll(routeToken, dx, dy) }
    }

    /** Safe zero-copy JNI wrapper sending lease-governed Unicode/IME text (`ControlMessage::InputText`). */
    fun sendInputText(text: String) {
        if (text.isEmpty()) return
        runCatching { UnbezelNative.nativeSendInputText(text) }
    }

    /** Safe zero-copy JNI wrapper releasing every held key, mouse button, and relative lock. */
    fun releaseAllRemoteInput() {
        runCatching { UnbezelNative.nativeReleaseAllInput() }
    }

    fun putTablePreview(key: String, bmp: Bitmap) {
        if (key !in _snapshot.value.table.allPreviewKeys) return
        val evicted = mutableListOf<String>()
        _tablePreviews.update { current ->
            val next = LinkedHashMap(current)
            next.remove(key)
            next[key] = bmp
            while (next.size > MAX_TABLE_PREVIEWS) {
                val oldest = next.keys.firstOrNull() ?: break
                next.remove(oldest)
                evicted.add(oldest)
            }
            next
        }
        if (evicted.isNotEmpty()) {
            MobileActions.tablePreviewEvicted(evicted)
        }
    }

    fun addListener(listener: () -> Unit) {
        listeners.add(listener)
    }

    fun removeListener(listener: () -> Unit) {
        listeners.remove(listener)
    }

    fun emitNotice(level: String, message: String) {
        if (message.isBlank()) return
        val notice = UiNotice(noticeSeq.incrementAndGet(), level, message)
        _notices.tryEmit(notice)
    }

    fun appendLog(level: String, msg: String, mirrorToNative: Boolean = true) {
        val ts = synchronized(timeFmt) { timeFmt.format(Date()) }
        val entry = LogEntryItem(ts, level, msg)
        Log.i("Unbezel", "[$ts] [${level.uppercase(Locale.US)}] $msg")
        val updated = synchronized(logBuffer) {
            logBuffer.addFirst(entry)
            while (logBuffer.size > 150) logBuffer.removeLast()
            logBuffer.toList()
        }
        _logs.value = updated
        if (mirrorToNative) {
            runCatching { UnbezelNative.nativeRecordLog(level, "android", msg) }
        }
        notifyChanged()
    }

    fun upsertPeer(peer: DiscoveredDesktopPeer) {
        if (!peer.supportsTables || peer.fingerprint.isBlank() || peer.fingerprint.equals("unknown", ignoreCase = true)) {
            removePeer(peer.id)
            return
        }
        synchronized(discoveredPeers) {
            discoveredPeers[peer.id] = peer
        }
        notifyChanged()
    }

    fun removePeer(id: String) {
        val removed = synchronized(discoveredPeers) { discoveredPeers.remove(id) }
        if (removed != null) notifyChanged()
    }

    fun snapshotPeers(): List<DiscoveredDesktopPeer> = synchronized(discoveredPeers) {
        discoveredPeers.values.toList()
    }

    fun exportLogsText(): String = synchronized(logBuffer) {
        logBuffer.joinToString("\n") { "[${it.timestamp}] [${it.level.uppercase(Locale.US)}] ${it.message}" }
    }

    fun notifyChanged() {
        mainHandler.post {
            for (l in listeners) l()
        }
    }
}
