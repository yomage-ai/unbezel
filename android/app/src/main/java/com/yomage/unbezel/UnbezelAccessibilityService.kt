package com.yomage.unbezel

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.graphics.Bitmap
import android.graphics.Path
import android.graphics.PixelFormat
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.Display
import android.view.Gravity
import android.view.View
import android.view.WindowManager
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.FrameLayout
import java.io.ByteArrayOutputStream
import kotlin.math.hypot
import kotlin.math.max

/**
 * Rootless Android input & screen-capture engine powered by AccessibilityService.
 * Renders the Unbezel pointer overlay, dispatches tap/drag/scroll gestures, injects
 * Unicode text into focused inputs, and captures screenshots on Android 11+.
 */
class UnbezelAccessibilityService : AccessibilityService() {
    companion object {
        @Volatile
        var instance: UnbezelAccessibilityService? = null
            private set
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private var wm: WindowManager? = null
    @Volatile
    private var overlayContainer: FrameLayout? = null
    private var cursorView: CursorOverlayView? = null

    private val cursorLock = Any()
    private var pendingCursorX: Float = -100f
    private var pendingCursorY: Float = -100f
    private var pendingCursorVisible: Boolean = false
    private var frameScheduled = false
    private var lastOverlayAttachAttemptMs: Long = 0L

    private val applyCursorFrame = Runnable {
        val x: Float
        val y: Float
        val visible: Boolean
        synchronized(cursorLock) {
            frameScheduled = false
            x = pendingCursorX
            y = pendingCursorY
            visible = pendingCursorVisible
        }
        val cv = cursorView
        if (cv == null) {
            if (visible) {
                attachCursorOverlay()
            }
            return@Runnable
        }
        if (visible) {
            cv.moveToScreen(x, y)
        }
        cv.visibility = if (visible) View.VISIBLE else View.INVISIBLE
    }

    private var dragActive = false
    private var dragStartX = 0f
    private var dragStartY = 0f

    override fun onServiceConnected() {
        super.onServiceConnected()
        instance = this
        UnbezelState.accessibilityConnected = true
        UnbezelState.appendLog("ok", "Android 无障碍服务已连接（支持光标、手势、文本注入与截屏）")
        attachCursorOverlay()
        UnbezelState.notifyChanged()
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {
        // Focus tracking handled on demand via rootInActiveWindow.
    }

    override fun onInterrupt() {
        hideCursor()
    }

    override fun onDestroy() {
        detachCursorOverlay()
        instance = null
        UnbezelState.accessibilityConnected = false
        UnbezelState.notifyChanged()
        super.onDestroy()
    }

    private fun attachCursorOverlay() {
        mainHandler.post {
            try {
                if (overlayContainer != null && cursorView != null) return@post
                val now = SystemClock.elapsedRealtime()
                if (lastOverlayAttachAttemptMs != 0L && now - lastOverlayAttachAttemptMs < 3_000L) {
                    return@post
                }
                lastOverlayAttachAttemptMs = now
                val manager = getSystemService(WINDOW_SERVICE) as WindowManager
                val container = FrameLayout(this).apply {
                    clipChildren = false
                    clipToPadding = false
                }
                val view = CursorOverlayView(this)
                container.addView(
                    view,
                    FrameLayout.LayoutParams(view.spriteSizePx, view.spriteSizePx)
                )
                val params = WindowManager.LayoutParams(
                    WindowManager.LayoutParams.MATCH_PARENT,
                    WindowManager.LayoutParams.MATCH_PARENT,
                    WindowManager.LayoutParams.TYPE_ACCESSIBILITY_OVERLAY,
                    WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or
                        WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE or
                        WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN or
                        WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS or
                        WindowManager.LayoutParams.FLAG_HARDWARE_ACCELERATED,
                    PixelFormat.TRANSLUCENT
                ).apply {
                    gravity = Gravity.TOP or Gravity.START
                    if (Build.VERSION.SDK_INT >= 30) {
                        setFitInsetsTypes(0)
                        layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
                    } else if (Build.VERSION.SDK_INT >= 28) {
                        layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
                    }
                }
                manager.addView(container, params)
                wm = manager
                overlayContainer = container
                cursorView = view
                applyCursorFrame.run()
            } catch (t: Throwable) {
                UnbezelState.appendLog("warn", "光标悬浮层初始化失败: ${t.message}")
            }
        }
    }

    private fun detachCursorOverlay() {
        mainHandler.post {
            try {
                overlayContainer?.let { wm?.removeView(it) }
            } catch (_: Throwable) {
            }
            overlayContainer = null
            cursorView = null
            wm = null
        }
    }

    fun movePointer(xPx: Float, yPx: Float, visible: Boolean) {
        // Keep both axes and visibility from the same native pointer event.
        synchronized(cursorLock) {
            pendingCursorX = xPx
            pendingCursorY = yPx
            pendingCursorVisible = visible
            if (frameScheduled) return
            frameScheduled = true
        }
        val container = overlayContainer
        if (container != null && container.isAttachedToWindow) {
            container.postOnAnimation(applyCursorFrame)
        } else {
            mainHandler.post(applyCursorFrame)
        }
    }

    fun hideCursor() {
        dragActive = false
        mainHandler.post { cursorView?.setPressedFeedback(false) }
        movePointer(-100f, -100f, false)
    }

    fun handleMouseButton(xPx: Float, yPx: Float, button: Int, down: Boolean) {
        mainHandler.post {
            when (button) {
                0 -> { // Left button: tap or drag
                    cursorView?.setPressedFeedback(down)
                    if (down) {
                        dragActive = true
                        dragStartX = xPx
                        dragStartY = yPx
                    } else if (dragActive) {
                        dragActive = false
                        val dist = hypot(xPx - dragStartX, yPx - dragStartY)
                        if (dist < 18f) {
                            dispatchTap(xPx, yPx)
                        } else {
                            dispatchDrag(dragStartX, dragStartY, xPx, yPx, 240L)
                        }
                    }
                }
                1 -> { // Right button -> Android Back
                    if (down) performGlobalAction(GLOBAL_ACTION_BACK)
                }
                2 -> { // Middle button -> Android Home
                    if (down) performGlobalAction(GLOBAL_ACTION_HOME)
                }
                3 -> { // Back button -> Back
                    if (down) performGlobalAction(GLOBAL_ACTION_BACK)
                }
                4 -> { // Forward button -> Recents
                    if (down) performGlobalAction(GLOBAL_ACTION_RECENTS)
                }
            }
        }
    }

    fun handleScroll(xPx: Float, yPx: Float, dx: Float, dy: Float) {
        mainHandler.post {
            val dm = resources.displayMetrics
            val cx = xPx.coerceIn(40f, dm.widthPixels - 40f)
            val cy = yPx.coerceIn(120f, dm.heightPixels - 120f)
            val stepY = (dy * 65f).coerceIn(-360f, 360f)
            val stepX = (dx * 65f).coerceIn(-360f, 360f)
            if (hypot(stepX, stepY) < 4f) return@post
            val endX = (cx + stepX).coerceIn(20f, dm.widthPixels - 20f)
            val endY = (cy + stepY).coerceIn(40f, dm.heightPixels - 40f)
            dispatchDrag(cx, cy, endX, endY, 120L)
        }
    }

    fun handleKey(keyName: String, down: Boolean) {
        if (!down) return
        mainHandler.post {
            when (keyName) {
                "Escape" -> performGlobalAction(GLOBAL_ACTION_BACK)
                "Home", "MetaLeft", "MetaRight" -> performGlobalAction(GLOBAL_ACTION_HOME)
                "Backspace" -> mutateFocusedText { existing ->
                    if (existing.isNotEmpty()) existing.dropLast(1) else existing
                }
                "Space" -> appendText(" ")
                "Enter" -> {
                    val focused = findFocusedEditable()
                    if (focused != null) {
                        if (Build.VERSION.SDK_INT >= 30) {
                            focused.performAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_IME_ENTER.id)
                        }
                        focused.recycle()
                    }
                }
                else -> {
                    val ch = keyNameToChar(keyName)
                    if (ch != null) appendText(ch.toString())
                }
            }
        }
    }

    fun handleTypeText(text: String) {
        mainHandler.post {
            appendText(text)
        }
    }

    fun captureScreenAsync(requestId: Long, maxWidth: Int) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
            UnbezelNative.nativeCompleteScreenshot(
                requestId,
                null,
                0,
                0,
                "Android 11+ (API 30) required for Accessibility takeScreenshot"
            )
            return
        }
        try {
            takeScreenshot(
                Display.DEFAULT_DISPLAY,
                mainExecutor,
                object : TakeScreenshotCallback {
                    override fun onSuccess(screenshot: ScreenshotResult) {
                        Thread {
                            try {
                                val hwBuf = screenshot.hardwareBuffer
                                val cs = screenshot.colorSpace
                                val hwBmp = Bitmap.wrapHardwareBuffer(hwBuf, cs)
                                hwBuf.close()
                                if (hwBmp == null) {
                                    UnbezelNative.nativeCompleteScreenshot(
                                        requestId,
                                        null,
                                        0,
                                        0,
                                        "wrapHardwareBuffer returned null"
                                    )
                                    return@Thread
                                }
                                val softBmp = hwBmp.copy(Bitmap.Config.ARGB_8888, false)
                                hwBmp.recycle()

                                val finalBmp = if (maxWidth > 0 && softBmp.width > maxWidth) {
                                    val targetH = max(
                                        1,
                                        (softBmp.height.toLong() * maxWidth / softBmp.width).toInt()
                                    )
                                    Bitmap.createScaledBitmap(softBmp, maxWidth, targetH, true).also {
                                        softBmp.recycle()
                                    }
                                } else {
                                    softBmp
                                }

                                val out = ByteArrayOutputStream(64 * 1024)
                                finalBmp.compress(Bitmap.CompressFormat.PNG, 90, out)
                                val w = finalBmp.width
                                val h = finalBmp.height
                                finalBmp.recycle()

                                UnbezelNative.nativeCompleteScreenshot(
                                    requestId,
                                    out.toByteArray(),
                                    w,
                                    h,
                                    ""
                                )
                            } catch (t: Throwable) {
                                UnbezelNative.nativeCompleteScreenshot(
                                    requestId,
                                    null,
                                    0,
                                    0,
                                    "screenshot encode error: ${t.message}"
                                )
                            }
                        }.start()
                    }

                    override fun onFailure(errorCode: Int) {
                        UnbezelNative.nativeCompleteScreenshot(
                            requestId,
                            null,
                            0,
                            0,
                            "Android takeScreenshot failed (code=$errorCode)"
                        )
                    }
                }
            )
        } catch (t: Throwable) {
            UnbezelNative.nativeCompleteScreenshot(
                requestId,
                null,
                0,
                0,
                "takeScreenshot exception: ${t.message}"
            )
        }
    }

    private fun dispatchTap(x: Float, y: Float) {
        val path = Path().apply { moveTo(x, y) }
        val stroke = GestureDescription.StrokeDescription(path, 0L, 40L)
        dispatchGesture(GestureDescription.Builder().addStroke(stroke).build(), null, null)
    }

    private fun dispatchDrag(x1: Float, y1: Float, x2: Float, y2: Float, durationMs: Long) {
        val path = Path().apply {
            moveTo(x1, y1)
            lineTo(x2, y2)
        }
        val stroke = GestureDescription.StrokeDescription(path, 0L, durationMs)
        dispatchGesture(GestureDescription.Builder().addStroke(stroke).build(), null, null)
    }

    private fun findFocusedEditable(): AccessibilityNodeInfo? {
        val root = rootInActiveWindow ?: return null
        return root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT)
    }

    private fun appendText(text: String) {
        mutateFocusedText { existing -> existing + text }
    }

    private fun mutateFocusedText(transform: (String) -> String) {
        val node = findFocusedEditable() ?: return
        try {
            val current = node.text?.toString() ?: ""
            val updated = transform(current)
            val args = Bundle().apply {
                putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, updated)
            }
            node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
        } finally {
            node.recycle()
        }
    }

    private fun keyNameToChar(name: String): Char? {
        if (name.startsWith("Key") && name.length == 4) {
            return name[3].lowercaseChar()
        }
        if (name.startsWith("Digit") && name.length == 6) {
            return name[5]
        }
        return null
    }
}
