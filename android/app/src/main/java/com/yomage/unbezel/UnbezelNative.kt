package com.yomage.unbezel

interface UnbezelCallback {
    fun onStateJson(json: String)
    fun onLog(level: String, message: String)
    fun onPointerMove(xPx: Float, yPx: Float, visible: Boolean)
    fun onMouseButton(xPx: Float, yPx: Float, button: Int, down: Boolean)
    fun onScroll(xPx: Float, yPx: Float, dx: Float, dy: Float)
    fun onKey(keyName: String, down: Boolean)
    fun onTypeText(text: String)
    fun onClipboardWrite(text: String, sensitive: Boolean, autoSync: Boolean)
    fun onFocusLost()
    fun onScreenshotRequest(requestId: Long, maxWidth: Int)
    fun onUiTreeRequest(requestId: Long, maxDepth: Int, includeInvisible: Boolean)
    fun onUiActionRequest(requestId: Long, actionJson: String)
    fun onCommandExecRequest(requestId: Long, requestJson: String)
    fun onUspFrameReady(
        sessionId: Long,
        frameId: Int,
        width: Int,
        height: Int,
        logicalWidth: Int,
        logicalHeight: Int,
    )
}

object UnbezelNative {
    init {
        System.loadLibrary("unbezel_android")
    }

    external fun nativeInit(
        deviceId: String,
        widthPx: Int,
        heightPx: Int,
        physWMm: Float,
        physHMm: Float,
        scaleFactor: Float,
        role: String,
        inboxDir: String,
        callback: UnbezelCallback
    ): String

    /** Reports the display after it was turned, folded, or went on or off. */
    external fun nativeSetScreen(
        widthPx: Int,
        heightPx: Int,
        physWMm: Float,
        physHMm: Float,
        scaleFactor: Float,
        active: Boolean
    )

    external fun nativeDispatchAction(actionJson: String): String
    external fun nativeGetSnapshot(): String
    external fun nativePersonal(request: String): String
    external fun nativeShutdown()
    external fun nativeSetAllowAgent(allowAgent: Boolean)
    external fun nativeSetRemotePermissions(
        allowAgent: Boolean,
        fileRead: Boolean,
        fileWrite: Boolean,
        commandExec: Boolean,
        enhancedReady: Boolean,
        allowedRootsJson: String
    )
    external fun nativeSetEnhancedModeReady(ready: Boolean)
    external fun nativeSetEnhancedDaemonEndpoint(socketName: String, token: String)
    external fun nativePushClipboard(text: String, manual: Boolean): Boolean
    external fun nativeExtractOtp(rawText: String): String
    external fun nativePushOtp(code: String, sender: String): String
    external fun nativePublishDeviceNotification(
        notificationId: String,
        appId: String,
        appName: String,
        unreadCount: Int,
        timestampMs: Long,
    ): String
    external fun nativeDismissDeviceNotification(
        notificationId: String?,
        appId: String?,
        timestampMs: Long,
    ): String
    external fun nativeCompleteScreenshot(
        requestId: Long,
        pngBytes: ByteArray?,
        width: Int,
        height: Int,
        error: String
    )
    external fun nativeCompleteUiTree(
        requestId: Long,
        treeJson: String?,
        error: String
    )
    external fun nativeCompleteUiAction(
        requestId: Long,
        ok: Boolean,
        error: String
    )
    external fun nativeCompleteCommandExec(
        requestId: Long,
        resultJson: String?,
        error: String
    )
    external fun nativeAdbGenerateCert(pkcs8Der: ByteArray): ByteArray?
    external fun nativeAdbWirelessPair(
        host: String,
        port: Int,
        pairingCode: String,
        pkcs8Der: ByteArray,
        certDer: ByteArray,
        adbPubKey: String
    ): String
    external fun nativeAdbWirelessExec(
        host: String,
        port: Int,
        pkcs8Der: ByteArray,
        certDer: ByteArray,
        command: String
    ): String
    external fun nativeDetectLanIp(): String
    external fun nativeRecordLog(level: String, subsystem: String, message: String)

    /**
     * Copies the latest decoded RGBA8 USP frame into [outBuffer] (must be a direct ByteBuffer).
     * Returns positive monotonic sequence on copy, `0` when no frame is ready, or `-requiredBytes`
     * when [outBuffer] is null or smaller than the frame.
     * [metaOut] receives `[frameId, width, height, logicalWidth, logicalHeight, displayIndex, byteLen, sessionIdLo, sessionIdHi]`.
     */
    external fun nativeCopyLatestUspFrame(outBuffer: java.nio.ByteBuffer?, metaOut: IntArray): Long

    external fun nativeSetRemoteControl(route: String?, keyboardCapture: Boolean)
    external fun nativeSendPointerMove(route: String, normalizedX: Float, normalizedY: Float)
    external fun nativeSendMouseButton(
        route: String,
        normalizedX: Float,
        normalizedY: Float,
        button: Int,
        down: Boolean,
    )
    external fun nativeSendScroll(
        route: String,
        normalizedX: Float,
        normalizedY: Float,
        dx: Float,
        dy: Float,
    )
    external fun nativeSendKey(route: String, code: String, down: Boolean)
    external fun nativeSendHotkey(route: String, modifiersCsv: String?, key: String)
    external fun nativeReleaseAllInput()
}
