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
import android.view.ViewConfiguration
import android.view.WindowManager
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.FrameLayout
import java.io.ByteArrayOutputStream
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.max
import kotlin.math.min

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

        private const val SCROLL_DP_PER_UNIT = 24f
        private const val SCROLL_MIN_PX_PER_UNIT = 36f
        private const val SCROLL_MAX_PX_PER_UNIT = 120f
        private const val SCROLL_MIN_MOVE_PX = 2f
        private const val SCROLL_MAX_SEGMENT_PX = 240f
        private const val SCROLL_MAX_PENDING_PX = 900f
        private const val SCROLL_SEGMENT_MIN_MS = 16L
        private const val SCROLL_SEGMENT_MAX_MS = 32L
        private const val SCROLL_LIFT_DURATION_MS = 16L
        private const val SCROLL_IDLE_LIFT_MS = 90L
        private const val SCROLL_PENDING_EXPIRE_MS = 250L
        private const val SCROLL_CALLBACK_TIMEOUT_MS = 1_000L
        private const val SCROLL_REANCHOR_DISTANCE_PX = 120f
        private const val MAX_PENDING_POINTER_GESTURES = 8
    }

    private data class ScrollBounds(
        val minX: Float,
        val maxX: Float,
        val minY: Float,
        val maxY: Float,
    )

    private sealed class PendingPointerGesture {
        data class Tap(val x: Float, val y: Float) : PendingPointerGesture()
        data class Drag(
            val x1: Float,
            val y1: Float,
            val x2: Float,
            val y2: Float,
            val durationMs: Long,
        ) : PendingPointerGesture()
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

    // Cross-thread coalescing mailbox for incoming scroll events (written on JNI thread, drained on mainHandler).
    private val scrollLock = Any()
    private var scrollMailboxEpoch = 0L
    private var queuedScrollEpoch = 0L
    private var queuedScrollX = 0f
    private var queuedScrollY = 0f
    private var queuedScrollDx = 0f
    private var queuedScrollDy = 0f
    private var queuedScrollResetPending = false
    private var scrollDrainScheduled = false
    private var scrollDrainScheduledEpoch = -1L

    // Main-thread serialized gesture & continuous scroll state (uses API 26+ continueStroke to avoid ACTION_CANCEL churn).
    private var scrollActiveStroke: GestureDescription.StrokeDescription? = null
    private var scrollActiveSessionEpoch = 0L
    private var scrollPendingEpoch = 0L
    private var gestureInFlight = false
    private var gestureDispatching = false
    private var gestureRecoveryAttempted = false
    private var gestureToken = 0L
    private var scrollAnchorX = 0f
    private var scrollAnchorY = 0f
    private var scrollAnchorValid = false
    private var scrollFingerX = 0f
    private var scrollFingerY = 0f
    private var scrollPendingDxPx = 0f
    private var scrollPendingDyPx = 0f
    private var scrollFinishRequested = false
    private val pendingPointerGestures = ArrayDeque<PendingPointerGesture>()

    private fun drainScrollOnMain(expectedEpoch: Long) {
        val xPx: Float
        val yPx: Float
        val dx: Float
        val dy: Float
        val resetPending: Boolean
        val epoch: Long
        synchronized(scrollLock) {
            if (queuedScrollEpoch != expectedEpoch) return
            scrollDrainScheduled = false
            scrollDrainScheduledEpoch = -1L
            xPx = queuedScrollX
            yPx = queuedScrollY
            dx = queuedScrollDx
            dy = queuedScrollDy
            resetPending = queuedScrollResetPending
            epoch = queuedScrollEpoch
            queuedScrollDx = 0f
            queuedScrollDy = 0f
            queuedScrollResetPending = false
        }
        if (dragActive || (dx == 0f && dy == 0f)) return

        val epochChanged = epoch > scrollPendingEpoch
        val movedToNewTarget = epochChanged || resetPending || (
            scrollAnchorValid &&
                hypot(xPx - scrollAnchorX, yPx - scrollAnchorY) > SCROLL_REANCHOR_DISTANCE_PX
            )
        if (movedToNewTarget) {
            // Never transfer pending movement from the previous pane or session to the new target.
            scrollPendingDxPx = 0f
            scrollPendingDyPx = 0f
            mainHandler.removeCallbacks(expirePendingScrollRunnable)
            if (scrollActiveStroke != null) {
                scrollFinishRequested = true
            }
        }
        scrollPendingEpoch = max(scrollPendingEpoch, epoch)
        if (!scrollAnchorValid || movedToNewTarget || scrollActiveStroke == null || scrollFinishRequested) {
            scrollAnchorX = xPx
            scrollAnchorY = yPx
            scrollAnchorValid = true
        }

        val pxPerUnit = (resources.displayMetrics.density * SCROLL_DP_PER_UNIT)
            .coerceIn(SCROLL_MIN_PX_PER_UNIT, SCROLL_MAX_PX_PER_UNIT)
        scrollPendingDxPx = (scrollPendingDxPx + dx * pxPerUnit)
            .coerceIn(-SCROLL_MAX_PENDING_PX, SCROLL_MAX_PENDING_PX)
        scrollPendingDyPx = (scrollPendingDyPx + dy * pxPerUnit)
            .coerceIn(-SCROLL_MAX_PENDING_PX, SCROLL_MAX_PENDING_PX)
        mainHandler.removeCallbacks(idleScrollLiftRunnable)
        stepGestureDispatcher()
    }

    private val continueGestureRunnable = Runnable {
        stepGestureDispatcher()
    }

    private val idleScrollLiftRunnable = Runnable {
        val active = scrollActiveStroke
        if (active != null && !gestureInFlight) {
            scrollPendingDxPx = 0f
            scrollPendingDyPx = 0f
            dispatchScrollLift(active)
        }
    }

    private val expirePendingScrollRunnable = Runnable {
        if (scrollActiveStroke == null && !gestureInFlight) {
            scrollPendingDxPx = 0f
            scrollPendingDyPx = 0f
            scrollAnchorValid = false
        }
    }

    private val gestureCallbackTimeoutRunnable = Runnable {
        if (!gestureInFlight) return@Runnable
        val staleActive = scrollActiveStroke
        gestureToken++
        gestureInFlight = false
        scrollActiveStroke = null
        scrollPendingDxPx = 0f
        scrollPendingDyPx = 0f
        scrollFinishRequested = false
        mainHandler.removeCallbacks(idleScrollLiftRunnable)
        mainHandler.removeCallbacks(expirePendingScrollRunnable)

        if (staleActive != null && !gestureRecoveryAttempted) {
            // Attempt one bounded lift so an accepted continuing stroke does not stay stuck down.
            gestureRecoveryAttempted = true
            dispatchScrollLift(staleActive)
            return@Runnable
        }

        gestureRecoveryAttempted = false
        stepGestureDispatcher()
    }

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
        resetAllGestureState()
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
        val boundaryEpoch = advanceScrollMailboxBoundary()
        mainHandler.post {
            dragActive = false
            cursorView?.setPressedFeedback(false)
            finishScrollSessionOnMain(boundaryEpoch = boundaryEpoch, clearPendingPointers = true)
        }
        movePointer(-100f, -100f, false)
    }

    fun handleMouseButton(xPx: Float, yPx: Float, button: Int, down: Boolean) {
        val boundaryEpoch = if (down) advanceScrollMailboxBoundary() else -1L
        mainHandler.post {
            if (down) {
                finishScrollSessionOnMain(
                    boundaryEpoch = boundaryEpoch,
                    clearPendingPointers = (button != 0),
                )
            }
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
                    if (down) {
                        dragActive = false
                        performGlobalAction(GLOBAL_ACTION_BACK)
                    }
                }
                2 -> { // Middle button -> Android Home
                    if (down) {
                        dragActive = false
                        performGlobalAction(GLOBAL_ACTION_HOME)
                    }
                }
                3 -> { // Back button -> Back
                    if (down) {
                        dragActive = false
                        performGlobalAction(GLOBAL_ACTION_BACK)
                    }
                }
                4 -> { // Forward button -> Recents
                    if (down) {
                        dragActive = false
                        performGlobalAction(GLOBAL_ACTION_RECENTS)
                    }
                }
            }
        }
    }

    fun handleScroll(xPx: Float, yPx: Float, dx: Float, dy: Float) {
        if (!dx.isFinite() || !dy.isFinite() || (dx == 0f && dy == 0f)) return
        val postEpoch: Long?
        synchronized(scrollLock) {
            val sameEpoch = queuedScrollEpoch == scrollMailboxEpoch
            val hasQueued = sameEpoch && (queuedScrollDx != 0f || queuedScrollDy != 0f)
            if (hasQueued && hypot(xPx - queuedScrollX, yPx - queuedScrollY) > SCROLL_REANCHOR_DISTANCE_PX) {
                queuedScrollDx = dx
                queuedScrollDy = dy
                queuedScrollResetPending = true
            } else if (sameEpoch) {
                queuedScrollDx += dx
                queuedScrollDy += dy
            } else {
                queuedScrollDx = dx
                queuedScrollDy = dy
                queuedScrollResetPending = false
            }
            queuedScrollEpoch = scrollMailboxEpoch
            queuedScrollX = xPx
            queuedScrollY = yPx
            if (scrollDrainScheduled && scrollDrainScheduledEpoch == scrollMailboxEpoch) {
                postEpoch = null
            } else {
                scrollDrainScheduled = true
                scrollDrainScheduledEpoch = scrollMailboxEpoch
                postEpoch = scrollMailboxEpoch
            }
        }
        if (postEpoch != null) {
            mainHandler.post { drainScrollOnMain(postEpoch) }
        }
    }

    fun handleKey(keyName: String, down: Boolean) {
        if (!down) return
        val isNavKey = keyName == "Escape" || keyName == "Home" || keyName == "MetaLeft" || keyName == "MetaRight"
        val boundaryEpoch = if (isNavKey) advanceScrollMailboxBoundary() else -1L
        mainHandler.post {
            when (keyName) {
                "Escape" -> {
                    dragActive = false
                    finishScrollSessionOnMain(boundaryEpoch = boundaryEpoch, clearPendingPointers = true)
                    performGlobalAction(GLOBAL_ACTION_BACK)
                }
                "Home", "MetaLeft", "MetaRight" -> {
                    dragActive = false
                    finishScrollSessionOnMain(boundaryEpoch = boundaryEpoch, clearPendingPointers = true)
                    performGlobalAction(GLOBAL_ACTION_HOME)
                }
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

    private fun computeScrollBounds(): ScrollBounds {
        val dm = resources.displayMetrics
        val width = dm.widthPixels.coerceAtLeast(100).toFloat()
        val height = dm.heightPixels.coerceAtLeast(100).toFloat()
        val marginX = max(48f, width * 0.08f).coerceAtMost(width * 0.25f)
        val topMargin = max(120f, height * 0.10f).coerceAtMost(height * 0.25f)
        val bottomMargin = max(140f, height * 0.12f).coerceAtMost(height * 0.25f)
        val minX = marginX
        val maxX = (width - marginX).coerceAtLeast(minX + 1f)
        val minY = topMargin
        val maxY = (height - bottomMargin).coerceAtLeast(minY + 1f)
        return ScrollBounds(minX, maxX, minY, maxY)
    }

    private fun clampSegmentDelta(dxPx: Float, dyPx: Float, bounds: ScrollBounds): Pair<Float, Float> {
        val maxSpan = min(
            SCROLL_MAX_SEGMENT_PX,
            min(bounds.maxX - bounds.minX, bounds.maxY - bounds.minY) * 0.45f,
        ).coerceAtLeast(SCROLL_MIN_MOVE_PX)
        val dist = hypot(dxPx, dyPx)
        if (dist <= maxSpan || dist <= 0f) {
            return dxPx to dyPx
        }
        val scale = maxSpan / dist
        return (dxPx * scale) to (dyPx * scale)
    }

    private fun pickScrollStart(
        anchorX: Float,
        anchorY: Float,
        dxPx: Float,
        dyPx: Float,
        bounds: ScrollBounds,
        minRunwayPx: Float,
    ): Pair<Float, Float> {
        var startX = anchorX.coerceIn(bounds.minX, bounds.maxX)
        var startY = anchorY.coerceIn(bounds.minY, bounds.maxY)

        // Keep the cursor coordinate on each axis whenever the intended segment fits.
        // Only shift along a genuinely constrained axis, by the minimum needed to fit.
        val needX = abs(dxPx)
        val needY = abs(dyPx)
        if (dxPx < 0f && startX - bounds.minX < needX) {
            val targetRunway = if (needX >= needY) max(needX, minRunwayPx) else needX
            startX = (bounds.minX + targetRunway).coerceIn(bounds.minX, bounds.maxX)
        } else if (dxPx > 0f && bounds.maxX - startX < needX) {
            val targetRunway = if (needX >= needY) max(needX, minRunwayPx) else needX
            startX = (bounds.maxX - targetRunway).coerceIn(bounds.minX, bounds.maxX)
        }

        if (dyPx < 0f && startY - bounds.minY < needY) {
            val targetRunway = if (needY >= needX) max(needY, minRunwayPx) else needY
            startY = (bounds.minY + targetRunway).coerceIn(bounds.minY, bounds.maxY)
        } else if (dyPx > 0f && bounds.maxY - startY < needY) {
            val targetRunway = if (needY >= needX) max(needY, minRunwayPx) else needY
            startY = (bounds.maxY - targetRunway).coerceIn(bounds.minY, bounds.maxY)
        }
        return startX to startY
    }

    private fun computeSegmentDurationMs(distancePx: Float): Long =
        (SCROLL_SEGMENT_MIN_MS + (distancePx / 20f).toLong())
            .coerceIn(SCROLL_SEGMENT_MIN_MS, SCROLL_SEGMENT_MAX_MS)

    private fun consumePendingScroll(actualDx: Float, actualDy: Float) {
        scrollPendingDxPx -= actualDx
        scrollPendingDyPx -= actualDy
        if (abs(scrollPendingDxPx) < 0.01f) scrollPendingDxPx = 0f
        if (abs(scrollPendingDyPx) < 0.01f) scrollPendingDyPx = 0f
    }

    private fun scheduleIdleScrollLift() {
        mainHandler.removeCallbacks(idleScrollLiftRunnable)
        mainHandler.postDelayed(idleScrollLiftRunnable, SCROLL_IDLE_LIFT_MS)
    }

    private fun stepGestureDispatcher() {
        if (gestureInFlight) return

        val active = scrollActiveStroke
        if (active != null && (scrollFinishRequested || pendingPointerGestures.isNotEmpty())) {
            scrollFinishRequested = false
            dispatchScrollLift(active)
            return
        }

        val nextPointer = pendingPointerGestures.removeFirstOrNull()
        if (nextPointer != null) {
            mainHandler.removeCallbacks(idleScrollLiftRunnable)
            mainHandler.removeCallbacks(expirePendingScrollRunnable)
            val stroke = when (nextPointer) {
                is PendingPointerGesture.Tap -> {
                    val path = Path().apply { moveTo(nextPointer.x, nextPointer.y) }
                    GestureDescription.StrokeDescription(path, 0L, 40L)
                }
                is PendingPointerGesture.Drag -> {
                    val path = Path().apply {
                        moveTo(nextPointer.x1, nextPointer.y1)
                        lineTo(nextPointer.x2, nextPointer.y2)
                    }
                    GestureDescription.StrokeDescription(path, 0L, nextPointer.durationMs)
                }
            }
            dispatchTrackedGesture(stroke, willContinue = false, isScrollGesture = false)
            return
        }

        stepScrollSession()
    }

    private fun stepScrollSession() {
        if (gestureInFlight) return

        val active = scrollActiveStroke
        val pendingDist = hypot(scrollPendingDxPx, scrollPendingDyPx)
        val dominantPending = max(abs(scrollPendingDxPx), abs(scrollPendingDyPx))
        val bounds = computeScrollBounds()
        val safeSpan = min(bounds.maxX - bounds.minX, bounds.maxY - bounds.minY)
        val touchSlop = ViewConfiguration.get(this).scaledTouchSlop.toFloat().coerceAtLeast(8f)
        val startThreshold = (touchSlop + 4f).coerceAtMost((safeSpan * 0.4f).coerceAtLeast(SCROLL_MIN_MOVE_PX))

        if (active == null) {
            // Require the dominant axis itself to exceed touchSlop so diagonal sub-slop motion
            // cannot fall through to a clickable child inside a single-axis ScrollView.
            if (dominantPending < startThreshold) {
                mainHandler.removeCallbacks(expirePendingScrollRunnable)
                if (pendingDist > 0f) {
                    mainHandler.postDelayed(expirePendingScrollRunnable, SCROLL_PENDING_EXPIRE_MS)
                }
                return
            }
            mainHandler.removeCallbacks(expirePendingScrollRunnable)
            val (segDx, segDy) = clampSegmentDelta(scrollPendingDxPx, scrollPendingDyPx, bounds)
            val (startX, startY) = pickScrollStart(
                scrollAnchorX,
                scrollAnchorY,
                segDx,
                segDy,
                bounds,
                startThreshold,
            )
            val targetX = (startX + segDx).coerceIn(bounds.minX, bounds.maxX)
            val targetY = (startY + segDy).coerceIn(bounds.minY, bounds.maxY)
            val actualDx = targetX - startX
            val actualDy = targetY - startY
            val dominantActual = max(abs(actualDx), abs(actualDy))
            if (dominantActual < startThreshold - 0.5f) {
                scrollPendingDxPx = 0f
                scrollPendingDyPx = 0f
                return
            }
            consumePendingScroll(actualDx, actualDy)
            val durationMs = computeSegmentDurationMs(hypot(actualDx, actualDy))
            val path = Path().apply {
                moveTo(startX, startY)
                lineTo(targetX, targetY)
            }
            val stroke = GestureDescription.StrokeDescription(path, 0L, durationMs, true)
            scrollActiveSessionEpoch = scrollPendingEpoch
            scrollFingerX = targetX
            scrollFingerY = targetY
            dispatchTrackedGesture(stroke, willContinue = true, isScrollGesture = true)
            return
        }

        if (pendingDist < SCROLL_MIN_MOVE_PX) {
            scheduleIdleScrollLift()
            return
        }

        mainHandler.removeCallbacks(idleScrollLiftRunnable)
        val (segDx, segDy) = clampSegmentDelta(scrollPendingDxPx, scrollPendingDyPx, bounds)
        val targetX = (scrollFingerX + segDx).coerceIn(bounds.minX, bounds.maxX)
        val targetY = (scrollFingerY + segDy).coerceIn(bounds.minY, bounds.maxY)
        val actualDx = targetX - scrollFingerX
        val actualDy = targetY - scrollFingerY
        val actualDist = hypot(actualDx, actualDy)
        val clippedOnDominantAxis = if (abs(segDy) >= abs(segDx)) {
            abs(segDy) - abs(actualDy) > 0.5f && abs(actualDy) < SCROLL_MIN_MOVE_PX
        } else {
            abs(segDx) - abs(actualDx) > 0.5f && abs(actualDx) < SCROLL_MIN_MOVE_PX
        }
        if (actualDist < SCROLL_MIN_MOVE_PX || clippedOnDominantAxis) {
            // Reached screen boundary along the scroll axis: lift cleanly while keeping
            // remaining pending deltas so the next stroke resumes with fresh runway.
            dispatchScrollLift(active)
            return
        }

        consumePendingScroll(actualDx, actualDy)
        val durationMs = computeSegmentDurationMs(actualDist)
        val path = Path().apply {
            moveTo(scrollFingerX, scrollFingerY)
            lineTo(targetX, targetY)
        }
        val nextStroke = active.continueStroke(path, 0L, durationMs, true)
        scrollFingerX = targetX
        scrollFingerY = targetY
        dispatchTrackedGesture(nextStroke, willContinue = true, isScrollGesture = true)
    }

    private fun dispatchScrollLift(active: GestureDescription.StrokeDescription) {
        mainHandler.removeCallbacks(idleScrollLiftRunnable)
        val liftPath = Path().apply { moveTo(scrollFingerX, scrollFingerY) }
        val liftStroke = active.continueStroke(liftPath, 0L, SCROLL_LIFT_DURATION_MS, false)
        dispatchTrackedGesture(liftStroke, willContinue = false, isScrollGesture = true)
    }

    private fun dispatchTrackedGesture(
        stroke: GestureDescription.StrokeDescription,
        willContinue: Boolean,
        isScrollGesture: Boolean,
    ) {
        val token = ++gestureToken
        gestureInFlight = true
        scrollActiveStroke = if (isScrollGesture && willContinue) stroke else null
        mainHandler.removeCallbacks(gestureCallbackTimeoutRunnable)
        mainHandler.postDelayed(gestureCallbackTimeoutRunnable, SCROLL_CALLBACK_TIMEOUT_MS)

        val callback = object : GestureResultCallback() {
            override fun onCompleted(gestureDescription: GestureDescription?) {
                if (token != gestureToken) return
                gestureInFlight = false
                gestureRecoveryAttempted = false
                mainHandler.removeCallbacks(gestureCallbackTimeoutRunnable)
                if (gestureDispatching) {
                    mainHandler.post(continueGestureRunnable)
                } else {
                    stepGestureDispatcher()
                }
            }

            override fun onCancelled(gestureDescription: GestureDescription?) {
                if (token != gestureToken) return
                gestureInFlight = false
                gestureRecoveryAttempted = false
                mainHandler.removeCallbacks(gestureCallbackTimeoutRunnable)
                if (isScrollGesture) {
                    clearScrollPendingAndStroke()
                }
                val hasWork = pendingPointerGestures.isNotEmpty() ||
                    (!isScrollGesture && (scrollPendingDxPx != 0f || scrollPendingDyPx != 0f))
                if (hasWork) {
                    if (gestureDispatching) {
                        mainHandler.post(continueGestureRunnable)
                    } else {
                        stepGestureDispatcher()
                    }
                }
            }
        }

        val gesture = GestureDescription.Builder().addStroke(stroke).build()
        gestureDispatching = true
        val dispatched = try {
            dispatchGesture(gesture, callback, mainHandler)
        } finally {
            gestureDispatching = false
        }
        if (!dispatched && token == gestureToken) {
            gestureInFlight = false
            gestureRecoveryAttempted = false
            mainHandler.removeCallbacks(gestureCallbackTimeoutRunnable)
            if (isScrollGesture) {
                clearScrollPendingAndStroke()
            }
            val hasWork = pendingPointerGestures.isNotEmpty() ||
                (!isScrollGesture && (scrollPendingDxPx != 0f || scrollPendingDyPx != 0f))
            if (hasWork) {
                mainHandler.post(continueGestureRunnable)
            }
        }
    }

    private fun advanceScrollMailboxBoundary(): Long = synchronized(scrollLock) {
        scrollMailboxEpoch++
        queuedScrollEpoch = scrollMailboxEpoch
        queuedScrollDx = 0f
        queuedScrollDy = 0f
        queuedScrollResetPending = false
        scrollDrainScheduled = false
        scrollDrainScheduledEpoch = -1L
        scrollMailboxEpoch
    }

    private fun clearScrollPendingAndStroke() {
        val boundaryEpoch = advanceScrollMailboxBoundary()
        scrollActiveStroke = null
        scrollPendingDxPx = 0f
        scrollPendingDyPx = 0f
        scrollPendingEpoch = boundaryEpoch
        scrollFinishRequested = false
        scrollAnchorValid = false
        mainHandler.removeCallbacks(idleScrollLiftRunnable)
        mainHandler.removeCallbacks(expirePendingScrollRunnable)
    }

    private fun resetAllGestureState() {
        clearScrollPendingAndStroke()
        pendingPointerGestures.clear()
        gestureToken++
        gestureInFlight = false
        gestureRecoveryAttempted = false
        mainHandler.removeCallbacks(gestureCallbackTimeoutRunnable)
        mainHandler.removeCallbacks(continueGestureRunnable)
    }

    private fun finishScrollSessionOnMain(
        boundaryEpoch: Long,
        clearPendingPointers: Boolean,
    ) {
        if (clearPendingPointers) {
            pendingPointerGestures.clear()
        }
        if (scrollPendingEpoch < boundaryEpoch) {
            scrollPendingDxPx = 0f
            scrollPendingDyPx = 0f
            scrollAnchorValid = false
            scrollPendingEpoch = boundaryEpoch
            mainHandler.removeCallbacks(expirePendingScrollRunnable)
        }
        mainHandler.removeCallbacks(idleScrollLiftRunnable)
        val active = scrollActiveStroke
        if (active == null || scrollActiveSessionEpoch >= boundaryEpoch) {
            return
        }
        if (gestureInFlight) {
            scrollFinishRequested = true
        } else {
            scrollFinishRequested = false
            dispatchScrollLift(active)
        }
    }

    private fun enqueuePointerGesture(gesture: PendingPointerGesture) {
        if (pendingPointerGestures.size >= MAX_PENDING_POINTER_GESTURES) {
            pendingPointerGestures.removeFirst()
        }
        pendingPointerGestures.addLast(gesture)
        stepGestureDispatcher()
    }

    private fun dispatchTap(x: Float, y: Float) {
        enqueuePointerGesture(PendingPointerGesture.Tap(x, y))
    }

    private fun dispatchDrag(x1: Float, y1: Float, x2: Float, y2: Float, durationMs: Long) {
        enqueuePointerGesture(PendingPointerGesture.Drag(x1, y1, x2, y2, durationMs))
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
