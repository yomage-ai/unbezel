package com.yomage.unbezel

interface UnbezelCallback {
    fun onStateJson(json: String)
    fun onLog(level: String, message: String)
    fun onPointerMove(xPx: Float, yPx: Float, visible: Boolean)
    fun onMouseButton(xPx: Float, yPx: Float, button: Int, down: Boolean)
    fun onScroll(xPx: Float, yPx: Float, dx: Float, dy: Float)
    fun onKey(keyName: String, down: Boolean)
    fun onTypeText(text: String)
    fun onClipboardWrite(text: String)
    fun onFocusLost()
    fun onScreenshotRequest(requestId: Long, maxWidth: Int)
    fun onMobileTable(json: String)
    fun onRemoteScreenshotJson(json: String)
    fun onRemoteActionResultJson(json: String)
    fun onShelfParked(payloadId: Long, source: String, fileSummary: String, totalBytes: Long, fileCount: Int)
    fun onFileReceived(payloadId: Long, relativePath: String, savedPath: String, bytes: Long, blake3: String)
    fun onInboundPending(reqId: Long, deviceId: String, platform: String, fingerprint: String, remoteAddr: String)
    fun onInboundCleared(reqId: Long)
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

    external fun nativeStartListen(port: Int, side: String, allowAgent: Boolean, trustedFps: String): String
    external fun nativeCheckConnection()
    external fun nativeConnect(target: String, side: String, allowAgent: Boolean, expectedFp: String, expectedId: String, attemptId: Long): String
    external fun nativeRespondInbound(reqId: Long, approve: Boolean, remember: Boolean)
    external fun nativePersonal(request: String): String
    external fun nativeShutdown()
    external fun nativeStop()
    external fun nativeSetAllowAgent(allowAgent: Boolean)
    external fun nativePushClipboard(text: String)
    external fun nativeRequestRemotePaste()
    external fun nativeSendFile(path: String): String
    external fun nativeMobileTable(request: String)
    external fun nativeTakeShelfItem(payloadId: Long)
    external fun nativeCompleteScreenshot(
        requestId: Long,
        pngBytes: ByteArray?,
        width: Int,
        height: Int,
        error: String
    )
    external fun nativeRequestRemoteScreenshot(maxWidth: Int): String
    external fun nativeRemoteClick(xPx: Float, yPx: Float, button: Int, count: Int): String
    external fun nativeRemoteScroll(dx: Float, dy: Float): String
    external fun nativeRemoteTypeText(text: String): String
    external fun nativeDetectLanIp(): String
}
