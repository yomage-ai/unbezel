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
    external fun nativePushClipboard(text: String)
    external fun nativeExtractOtp(rawText: String): String
    external fun nativePushOtp(code: String, sender: String): String
    external fun nativeCompleteScreenshot(
        requestId: Long,
        pngBytes: ByteArray?,
        width: Int,
        height: Int,
        error: String
    )
    external fun nativeDetectLanIp(): String
}
