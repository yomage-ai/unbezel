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
    fun onFileReceived(relativePath: String, savedPath: String, bytes: Long, blake3: String)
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

    external fun nativeStartListen(port: Int, side: String, allowAgent: Boolean): String
    external fun nativeConnect(target: String, side: String, allowAgent: Boolean): String
    external fun nativeStop()
    external fun nativePushClipboard(text: String)
    external fun nativeRequestRemotePaste()
    external fun nativeSendFile(path: String): String
    external fun nativeCompleteScreenshot(
        requestId: Long,
        pngBytes: ByteArray?,
        width: Int,
        height: Int,
        error: String
    )
}
