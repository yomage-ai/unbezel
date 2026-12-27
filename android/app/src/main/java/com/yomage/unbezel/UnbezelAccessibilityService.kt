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
import android.util.DisplayMetrics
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

        private const val SCROLL_DP_PER_UNIT = 48f
        private const val SCROLL_MIN_PX_PER_UNIT = 72f
        private const val SCROLL_MAX_PX_PER_UNIT = 220f
        private const val SCROLL_MIN_MOVE_PX = 2f
        private const val SCROLL_MAX_SEGMENT_PX = 360f
        private const val SCROLL_MAX_PENDING_PX = 1_400f
        private const val SCROLL_SEGMENT_MIN_MS = 16L
        private const val SCROLL_SEGMENT_MAX_MS = 32L
        private const val SCROLL_LIFT_DURATION_MS = 16L
        private const val SCROLL_IDLE_LIFT_MS = 150L
        private const val SCROLL_PENDING_EXPIRE_MS = 250L
        private const val SCROLL_CALLBACK_TIMEOUT_MS = 1_000L
        private const val SCROLL_REANCHOR_DISTANCE_PX = 120f

        private const val TOUCH_MIN_MOVE_PX = 1.5f
        private const val TOUCH_TAP_SLOP_PX = 18f
        private const val TOUCH_DOWN_DURATION_MS = 16L
        private const val TOUCH_SEGMENT_MIN_MS = 16L
        private const val TOUCH_SEGMENT_MAX_MS = 24L
        private const val TOUCH_LIFT_DURATION_MS = 16L
        private const val TOUCH_HOLD_SETTLE_DURATION_MS = 60L
        private const val TOUCH_HOLD_SETTLE_STEP_PX = 1f
        // Even count of alternating +/-1px pulses yields zero net drift while emitting real
        // ACTION_MOVE samples across typical OEM Recents pause detection windows (~45..700ms).
        private val TOUCH_HOLD_SETTLE_DELAYS_MS = longArrayOf(45L, 140L, 140L, 160L)
        private const val MAX_PENDING_TOUCH_COMMANDS = 16
    }

    private data class ScrollBounds(
        val minX: Float,
        val maxX: Float,
        val minY: Float,
        val maxY: Float,
    )

    private sealed class TouchCommand {
        data class Down(
            val x: Float,
            val y: Float,
            var targetX: Float = x,
            var targetY: Float = y,
        ) : TouchCommand()

        data class Up(val x: Float, val y: Float) : TouchCommand()
    }

    private enum class ActiveGestureKind {
        NONE,
        SCROLL,
        TOUCH,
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

    // Cross-thread button-epoch-scoped touch-move mailbox so cursor coalescing never crosses
    // mouse-down/up or focus-loss boundaries.
    private val touchMoveLock = Any()
    private var touchMoveMailboxEpoch = 0L
    private var queuedTouchMoveEpoch = 0L
    private var queuedTouchMoveX = 0f
    private var queuedTouchMoveY = 0f
    private var queuedTouchMoveValid = false
    private var touchMoveDrainScheduled = false
    private var touchMoveDrainScheduledEpoch = -1L

    // Main-thread live left-button touch/drag/hold state (uses API 26+ continueStroke).
    private var physicalLeftDown = false
    private var touchActiveStroke: GestureDescription.StrokeDescription? = null
    private var touchFingerX = 0f
    private var touchFingerY = 0f
    private var touchTargetX = 0f
    private var touchTargetY = 0f
    private var touchMovedSinceDown = false
    private var touchHoldSettlePulseIndex = 0
    private var touchHoldSettleDir = 1f
    private var touchReleaseRequested = false
    private val pendingTouchCommands = ArrayDeque<TouchCommand>()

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
        if (physicalLeftDown || (dx == 0f && dy == 0f)) return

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

    private val touchHoldSettleRunnable = Runnable {
        val active = touchActiveStroke
        if (active != null && !gestureInFlight && !touchReleaseRequested &&
            touchHoldSettlePulseIndex < TOUCH_HOLD_SETTLE_DELAYS_MS.size
        ) {
            // AOSP MotionEventInjector rejects zero-displacement willContinue=true continuations
            // because they emit 0 MotionEvents. Use a 1px alternating settle micro-step over 60ms
            // (~17 px/s ≈ 0 velocity) and track its exact endpoint for unbroken continuity.
            val (w, _) = resolveRealDisplaySizePx()
            val maxX = (w - 1).coerceAtLeast(1).toFloat()
            val stepDir = when {
                touchFingerX + touchHoldSettleDir * TOUCH_HOLD_SETTLE_STEP_PX in 0f..maxX -> touchHoldSettleDir
                touchFingerX - touchHoldSettleDir * TOUCH_HOLD_SETTLE_STEP_PX in 0f..maxX -> -touchHoldSettleDir
                else -> 0f
            }
            if (stepDir == 0f) return@Runnable
            val nextX = (touchFingerX + stepDir * TOUCH_HOLD_SETTLE_STEP_PX).coerceIn(0f, maxX)
            if (abs(nextX - touchFingerX) < 0.5f) return@Runnable
            touchHoldSettlePulseIndex++
            touchHoldSettleDir = -stepDir
            val holdPath = Path().apply {
                moveTo(touchFingerX, touchFingerY)
                lineTo(nextX, touchFingerY)
            }
            touchFingerX = nextX
            touchTargetX = nextX
            touchTargetY = touchFingerY
            val holdStroke = active.continueStroke(holdPath, 0L, TOUCH_HOLD_SETTLE_DURATION_MS, true)
            dispatchTrackedGesture(holdStroke, willContinue = true, kind = ActiveGestureKind.TOUCH)
        }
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
        val staleTouch = touchActiveStroke
        val staleScroll = scrollActiveStroke
        gestureToken++
        gestureInFlight = false
        touchActiveStroke = null
        touchReleaseRequested = false
        touchMovedSinceDown = false
        touchHoldSettlePulseIndex = 0
        scrollActiveStroke = null
        scrollPendingDxPx = 0f
        scrollPendingDyPx = 0f
        scrollFinishRequested = false
        mainHandler.removeCallbacks(touchHoldSettleRunnable)
        mainHandler.removeCallbacks(idleScrollLiftRunnable)
        mainHandler.removeCallbacks(expirePendingScrollRunnable)

        if (!gestureRecoveryAttempted) {
            if (staleTouch != null) {
                gestureRecoveryAttempted = true
                val liftPath = Path().apply { moveTo(touchFingerX, touchFingerY) }
                val liftStroke = staleTouch.continueStroke(liftPath, 0L, TOUCH_LIFT_DURATION_MS, false)
                dispatchTrackedGesture(liftStroke, willContinue = false, kind = ActiveGestureKind.TOUCH)
                return@Runnable
            }
            if (staleScroll != null) {
                // Attempt one bounded lift so an accepted continuing stroke does not stay stuck down.
                gestureRecoveryAttempted = true
                dispatchScrollLift(staleScroll)
                return@Runnable
            }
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
        if (visible && xPx.isFinite() && yPx.isFinite()) {
            val postEpoch: Long?
            synchronized(touchMoveLock) {
                queuedTouchMoveEpoch = touchMoveMailboxEpoch
                queuedTouchMoveX = xPx
                queuedTouchMoveY = yPx
                queuedTouchMoveValid = true
                if (touchMoveDrainScheduled && touchMoveDrainScheduledEpoch == touchMoveMailboxEpoch) {
                    postEpoch = null
                } else {
                    touchMoveDrainScheduled = true
                    touchMoveDrainScheduledEpoch = touchMoveMailboxEpoch
                    postEpoch = touchMoveMailboxEpoch
                }
            }
            if (postEpoch != null) {
                mainHandler.post { drainTouchMoveOnMain(postEpoch) }
            }
        }
        // Keep both axes and visibility from the same native pointer event for overlay rendering.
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
        advanceTouchMoveBoundary()
        val boundaryEpoch = advanceScrollMailboxBoundary()
        mainHandler.post {
            finishSessionsOnMain(
                boundaryEpoch = boundaryEpoch,
                terminateActiveTouch = true,
                clearPendingTouch = true,
            )
        }
        movePointer(-100f, -100f, false)
    }

    fun handleMouseButton(xPx: Float, yPx: Float, button: Int, down: Boolean) {
        if (button == 0 || down) {
            advanceTouchMoveBoundary()
        }
        val boundaryEpoch = if (down) advanceScrollMailboxBoundary() else -1L
        mainHandler.post {
            when (button) {
                0 -> { // Left button: real-time touch down, live drag, hold, and release
                    cursorView?.setPressedFeedback(down)
                    if (down) {
                        finishSessionsOnMain(
                            boundaryEpoch = boundaryEpoch,
                            terminateActiveTouch = false,
                            clearPendingTouch = false,
                        )
                        physicalLeftDown = true
                        if (touchActiveStroke != null && !touchReleaseRequested && pendingTouchCommands.isEmpty()) {
                            // Defensive: if a prior Up was lost, release the orphaned touch before starting a new one.
                            touchTargetX = touchFingerX
                            touchTargetY = touchFingerY
                            touchReleaseRequested = true
                        }
                        enqueueTouchCommand(TouchCommand.Down(xPx, yPx))
                        stepGestureDispatcher()
                    } else {
                        physicalLeftDown = false
                        if (pendingTouchCommands.isEmpty() && touchActiveStroke != null && !touchReleaseRequested) {
                            val (ux, uy) = clampTouchPoint(xPx, yPx)
                            touchTargetX = ux
                            touchTargetY = uy
                            touchReleaseRequested = true
                            mainHandler.removeCallbacks(touchHoldSettleRunnable)
                            stepGestureDispatcher()
                        } else if (hasUnmatchedQueuedTouchDown()) {
                            enqueueTouchCommand(TouchCommand.Up(xPx, yPx))
                            stepGestureDispatcher()
                        }
                    }
                }
                1 -> { // Right button -> Android Back
                    if (down) {
                        finishSessionsOnMain(
                            boundaryEpoch = boundaryEpoch,
                            terminateActiveTouch = true,
                            clearPendingTouch = true,
                        )
                        performGlobalAction(GLOBAL_ACTION_BACK)
                    }
                }
                2 -> { // Middle button -> Android Home
                    if (down) {
                        finishSessionsOnMain(
                            boundaryEpoch = boundaryEpoch,
                            terminateActiveTouch = true,
                            clearPendingTouch = true,
                        )
                        performGlobalAction(GLOBAL_ACTION_HOME)
                    }
                }
                3 -> { // Back button -> Back
                    if (down) {
                        finishSessionsOnMain(
                            boundaryEpoch = boundaryEpoch,
                            terminateActiveTouch = true,
                            clearPendingTouch = true,
                        )
                        performGlobalAction(GLOBAL_ACTION_BACK)
                    }
                }
                4 -> { // Forward button -> Recents
                    if (down) {
                        finishSessionsOnMain(
                            boundaryEpoch = boundaryEpoch,
                            terminateActiveTouch = true,
                            clearPendingTouch = true,
                        )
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

    // Main-thread Shift tracking for Default Mode text entry.
    private var shiftDown = false

    fun handleKey(keyName: String, down: Boolean) {
        if (keyName == "ShiftLeft" || keyName == "ShiftRight") {
            mainHandler.post { shiftDown = down }
            return
        }
        if (!down) return
        val isNavKey = keyName == "Escape" || keyName == "Home" || keyName == "MetaLeft" || keyName == "MetaRight"
        if (isNavKey) {
            advanceTouchMoveBoundary()
        }
        val boundaryEpoch = if (isNavKey) advanceScrollMailboxBoundary() else -1L
        mainHandler.post {
            when (keyName) {
                "Escape" -> {
                    finishSessionsOnMain(
                        boundaryEpoch = boundaryEpoch,
                        terminateActiveTouch = true,
                        clearPendingTouch = true,
                    )
                    performGlobalAction(GLOBAL_ACTION_BACK)
                }
                "Home", "MetaLeft", "MetaRight" -> {
                    finishSessionsOnMain(
                        boundaryEpoch = boundaryEpoch,
                        terminateActiveTouch = true,
                        clearPendingTouch = true,
                    )
                    performGlobalAction(GLOBAL_ACTION_HOME)
                }
                "Backspace" -> {
                    if (!mutateFocusedText { existing ->
                            if (existing.isNotEmpty()) existing.dropLast(1) else existing
                        }
                    ) {
                        EnhancedShellManager.tryInjectKeyNameAsync(keyName)
                    }
                }
                "Space" -> {
                    if (!appendText(" ")) {
                        EnhancedShellManager.tryInjectKeyNameAsync(keyName)
                    }
                }
                "Enter" -> {
                    val focused = findFocusedEditable()
                    var handled = false
                    if (focused != null) {
                        if (Build.VERSION.SDK_INT >= 30) {
                            handled = focused.performAction(
                                AccessibilityNodeInfo.AccessibilityAction.ACTION_IME_ENTER.id
                            )
                        }
                        focused.recycle()
                    }
                    if (!handled) {
                        EnhancedShellManager.tryInjectKeyNameAsync(keyName)
                    }
                }
                else -> {
                    val ch = keyNameToChar(keyName, shiftDown)
                    if (ch != null) {
                        if (!appendText(ch.toString())) {
                            EnhancedShellManager.tryInjectKeyNameAsync(keyName)
                        }
                    } else {
                        // Delegate arrows, Tab, Delete, PageUp/Down, volume, etc. to Enhanced Mode when active.
                        EnhancedShellManager.tryInjectKeyNameAsync(keyName)
                    }
                }
            }
        }
    }

    fun handleTypeText(text: String) {
        mainHandler.post {
            if (!appendText(text)) {
                EnhancedShellManager.tryInputTextAsync(text)
            }
        }
    }

    fun dumpUiTreeAsync(requestId: Long, maxDepth: Int, includeInvisible: Boolean) {
        mainHandler.post {
            try {
                val (w, h) = resolveRealDisplaySizePx()
                val json = AndroidUiAutomation.dumpAccessibilityTreeJson(
                    service = this,
                    displayWidth = w,
                    displayHeight = h,
                    maxDepth = maxDepth,
                    includeInvisible = includeInvisible,
                )
                UnbezelNative.nativeCompleteUiTree(requestId, json, "")
            } catch (t: Throwable) {
                UnbezelNative.nativeCompleteUiTree(
                    requestId,
                    null,
                    "Accessibility UI tree capture failed: ${t.message}",
                )
            }
        }
    }

    fun performUiActionAsync(requestId: Long, actionJson: String) {
        mainHandler.post {
            try {
                val (w, h) = resolveRealDisplaySizePx()
                AndroidUiAutomation.executeActionWithAccessibility(
                    service = this,
                    actionJson = actionJson,
                    displayWidth = w,
                    displayHeight = h,
                    onTapFallback = { x, y ->
                        val (sx, sy) = clampTouchPoint(x, y)
                        val path = Path().apply { moveTo(sx, sy) }
                        val stroke = GestureDescription.StrokeDescription(path, 0L, 40L)
                        dispatchTrackedGesture(stroke, willContinue = false, kind = ActiveGestureKind.TOUCH)
                    },
                    onComplete = { ok, err ->
                        UnbezelNative.nativeCompleteUiAction(requestId, ok, err)
                    },
                )
            } catch (t: Throwable) {
                UnbezelNative.nativeCompleteUiAction(
                    requestId,
                    false,
                    "UI action exception: ${t.message}",
                )
            }
        }
    }

    fun captureScreenAsync(
        requestId: Long,
        maxWidth: Int,
        onFallbackFailure: ((String) -> Unit)? = null,
    ) {
        val fail: (String) -> Unit = { msg ->
            if (onFallbackFailure != null) {
                onFallbackFailure(msg)
            } else {
                UnbezelNative.nativeCompleteScreenshot(requestId, null, 0, 0, msg)
            }
        }
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
            fail("Android 11+ (API 30) required for Accessibility takeScreenshot")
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
                                    fail("wrapHardwareBuffer returned null")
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
                                fail("screenshot encode error: ${t.message}")
                            }
                        }.start()
                    }

                    override fun onFailure(errorCode: Int) {
                        fail("Android takeScreenshot failed (code=$errorCode)")
                    }
                }
            )
        } catch (t: Throwable) {
            fail("takeScreenshot exception: ${t.message}")
        }
    }

    private fun resolveRealDisplaySizePx(): Pair<Int, Int> {
        val manager = wm ?: (getSystemService(WINDOW_SERVICE) as? WindowManager)
        if (manager != null) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val bounds = manager.maximumWindowMetrics.bounds
                if (bounds.width() > 0 && bounds.height() > 0) {
                    return bounds.width() to bounds.height()
                }
            } else {
                @Suppress("DEPRECATION")
                val realDm = DisplayMetrics()
                @Suppress("DEPRECATION")
                manager.defaultDisplay?.getRealMetrics(realDm)
                if (realDm.widthPixels > 0 && realDm.heightPixels > 0) {
                    return realDm.widthPixels to realDm.heightPixels
                }
            }
        }
        val dm = resources.displayMetrics
        return dm.widthPixels.coerceAtLeast(100) to dm.heightPixels.coerceAtLeast(100)
    }

    private fun clampTouchPoint(xPx: Float, yPx: Float): Pair<Float, Float> {
        val (w, h) = resolveRealDisplaySizePx()
        val maxX = (w - 1).coerceAtLeast(1).toFloat()
        val maxY = (h - 1).coerceAtLeast(1).toFloat()
        val safeX = if (xPx.isFinite()) xPx.coerceIn(0f, maxX) else 0f
        val safeY = if (yPx.isFinite()) yPx.coerceIn(0f, maxY) else 0f
        return safeX to safeY
    }

    private fun computeTouchSegmentDurationMs(distancePx: Float): Long =
        (TOUCH_SEGMENT_MIN_MS + (distancePx / 80f).toLong())
            .coerceIn(TOUCH_SEGMENT_MIN_MS, TOUCH_SEGMENT_MAX_MS)

    private fun hasUnmatchedQueuedTouchDown(): Boolean {
        var balance = 0
        for (cmd in pendingTouchCommands) {
            when (cmd) {
                is TouchCommand.Down -> balance++
                is TouchCommand.Up -> if (balance > 0) balance--
            }
        }
        return balance > 0
    }

    private fun enqueueTouchCommand(cmd: TouchCommand) {
        if (pendingTouchCommands.size >= MAX_PENDING_TOUCH_COMMANDS) {
            // Evict the oldest complete Down+Up pair when possible so we never orphan an Up.
            val first = pendingTouchCommands.firstOrNull()
            if (first is TouchCommand.Down && pendingTouchCommands.size >= 2 &&
                pendingTouchCommands.elementAt(1) is TouchCommand.Up
            ) {
                pendingTouchCommands.removeFirst()
                pendingTouchCommands.removeFirst()
            } else {
                pendingTouchCommands.removeFirst()
            }
        }
        pendingTouchCommands.addLast(cmd)
    }

    private fun advanceTouchMoveBoundary(): Long = synchronized(touchMoveLock) {
        touchMoveMailboxEpoch++
        queuedTouchMoveEpoch = touchMoveMailboxEpoch
        queuedTouchMoveValid = false
        touchMoveDrainScheduled = false
        touchMoveDrainScheduledEpoch = -1L
        touchMoveMailboxEpoch
    }

    private fun drainTouchMoveOnMain(expectedEpoch: Long) {
        val xPx: Float
        val yPx: Float
        synchronized(touchMoveLock) {
            if (!queuedTouchMoveValid || queuedTouchMoveEpoch != expectedEpoch) return
            touchMoveDrainScheduled = false
            touchMoveDrainScheduledEpoch = -1L
            xPx = queuedTouchMoveX
            yPx = queuedTouchMoveY
            queuedTouchMoveValid = false
        }
        onTouchPointerMovedOnMain(xPx, yPx)
    }

    private fun onTouchPointerMovedOnMain(xPx: Float, yPx: Float) {
        if (!physicalLeftDown) return
        val (nx, ny) = clampTouchPoint(xPx, yPx)
        val openQueuedDown = pendingTouchCommands.lastOrNull() as? TouchCommand.Down
        if (openQueuedDown != null) {
            // Track live movement on the most recent unmatched queued Down without mutating
            // any earlier active release or already-completed queued click pairs.
            openQueuedDown.targetX = nx
            openQueuedDown.targetY = ny
            return
        }
        if (touchActiveStroke != null && !touchReleaseRequested && pendingTouchCommands.isEmpty()) {
            touchTargetX = nx
            touchTargetY = ny
            if (hypot(touchTargetX - touchFingerX, touchTargetY - touchFingerY) >= TOUCH_MIN_MOVE_PX) {
                mainHandler.removeCallbacks(touchHoldSettleRunnable)
                touchHoldSettlePulseIndex = 0
                stepGestureDispatcher()
            }
        }
    }

    private fun startLiveTouch(down: TouchCommand.Down) {
        mainHandler.removeCallbacks(idleScrollLiftRunnable)
        mainHandler.removeCallbacks(expirePendingScrollRunnable)
        mainHandler.removeCallbacks(touchHoldSettleRunnable)
        val (sx, sy) = clampTouchPoint(down.x, down.y)
        touchFingerX = sx
        touchFingerY = sy
        touchMovedSinceDown = false
        touchHoldSettlePulseIndex = 0
        touchHoldSettleDir = 1f

        // Fast path: if the matching Up already arrived before we could even touch down
        // (e.g., a quick tap queued while a scroll lift was finishing), inject it in a single gesture.
        val nextCmd = pendingTouchCommands.firstOrNull()
        if (nextCmd is TouchCommand.Up) {
            pendingTouchCommands.removeFirst()
            touchReleaseRequested = false
            val (ux, uy) = clampTouchPoint(nextCmd.x, nextCmd.y)
            val dist = hypot(ux - sx, uy - sy)
            val stroke = if (dist < TOUCH_TAP_SLOP_PX) {
                val path = Path().apply { moveTo(sx, sy) }
                GestureDescription.StrokeDescription(path, 0L, 40L)
            } else {
                val path = Path().apply {
                    moveTo(sx, sy)
                    lineTo(ux, uy)
                }
                GestureDescription.StrokeDescription(path, 0L, computeTouchSegmentDurationMs(dist))
            }
            dispatchTrackedGesture(stroke, willContinue = false, kind = ActiveGestureKind.TOUCH)
            return
        }

        val (tx, ty) = clampTouchPoint(down.targetX, down.targetY)
        touchTargetX = tx
        touchTargetY = ty
        touchReleaseRequested = false

        val path = Path().apply { moveTo(sx, sy) }
        val downStroke = GestureDescription.StrokeDescription(path, 0L, TOUCH_DOWN_DURATION_MS, true)
        dispatchTrackedGesture(downStroke, willContinue = true, kind = ActiveGestureKind.TOUCH)
    }

    private fun stepActiveTouch(active: GestureDescription.StrokeDescription) {
        mainHandler.removeCallbacks(touchHoldSettleRunnable)
        val dist = hypot(touchTargetX - touchFingerX, touchTargetY - touchFingerY)
        if (touchReleaseRequested || pendingTouchCommands.firstOrNull() is TouchCommand.Down) {
            touchReleaseRequested = false
            touchMovedSinceDown = false
            touchHoldSettlePulseIndex = 0
            val moved = dist >= TOUCH_MIN_MOVE_PX
            val path = Path().apply {
                moveTo(touchFingerX, touchFingerY)
                if (moved) {
                    lineTo(touchTargetX, touchTargetY)
                }
            }
            val durationMs = if (moved) {
                computeTouchSegmentDurationMs(dist)
            } else {
                TOUCH_LIFT_DURATION_MS
            }
            if (moved) {
                touchFingerX = touchTargetX
                touchFingerY = touchTargetY
            }
            val liftStroke = active.continueStroke(path, 0L, durationMs, false)
            dispatchTrackedGesture(liftStroke, willContinue = false, kind = ActiveGestureKind.TOUCH)
            return
        }

        if (dist >= TOUCH_MIN_MOVE_PX) {
            touchMovedSinceDown = true
            touchHoldSettlePulseIndex = 0
            val path = Path().apply {
                moveTo(touchFingerX, touchFingerY)
                lineTo(touchTargetX, touchTargetY)
            }
            val durationMs = computeTouchSegmentDurationMs(dist)
            touchFingerX = touchTargetX
            touchFingerY = touchTargetY
            val moveStroke = active.continueStroke(path, 0L, durationMs, true)
            dispatchTrackedGesture(moveStroke, willContinue = true, kind = ActiveGestureKind.TOUCH)
            return
        }

        // Finger is held stationary while mouse button remains down: after a drag, emit bounded
        // stationary hold-settle pulses so VelocityTracker & MotionPauseDetector trigger Recents cleanly.
        if (touchMovedSinceDown && touchHoldSettlePulseIndex < TOUCH_HOLD_SETTLE_DELAYS_MS.size) {
            val delayMs = TOUCH_HOLD_SETTLE_DELAYS_MS[touchHoldSettlePulseIndex]
            mainHandler.postDelayed(touchHoldSettleRunnable, delayMs)
        }
    }

    private fun computeScrollBounds(): ScrollBounds {
        val (w, h) = resolveRealDisplaySizePx()
        val width = w.coerceAtLeast(100).toFloat()
        val height = h.coerceAtLeast(100).toFloat()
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

        val activeScroll = scrollActiveStroke
        if (activeScroll != null && (scrollFinishRequested || pendingTouchCommands.isNotEmpty())) {
            scrollFinishRequested = false
            dispatchScrollLift(activeScroll)
            return
        }

        val activeTouch = touchActiveStroke
        if (activeTouch != null) {
            stepActiveTouch(activeTouch)
            return
        }

        while (pendingTouchCommands.isNotEmpty()) {
            when (val cmd = pendingTouchCommands.removeFirst()) {
                is TouchCommand.Down -> {
                    startLiveTouch(cmd)
                    return
                }
                is TouchCommand.Up -> {
                    // Orphan Up (e.g., after an active touch was cancelled by the OS): skip safely.
                }
            }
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
            dispatchTrackedGesture(stroke, willContinue = true, kind = ActiveGestureKind.SCROLL)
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
        dispatchTrackedGesture(nextStroke, willContinue = true, kind = ActiveGestureKind.SCROLL)
    }

    private fun dispatchScrollLift(active: GestureDescription.StrokeDescription) {
        mainHandler.removeCallbacks(idleScrollLiftRunnable)
        val liftPath = Path().apply { moveTo(scrollFingerX, scrollFingerY) }
        val liftStroke = active.continueStroke(liftPath, 0L, SCROLL_LIFT_DURATION_MS, false)
        dispatchTrackedGesture(liftStroke, willContinue = false, kind = ActiveGestureKind.SCROLL)
    }

    private fun dispatchTrackedGesture(
        stroke: GestureDescription.StrokeDescription,
        willContinue: Boolean,
        kind: ActiveGestureKind,
    ) {
        val token = ++gestureToken
        gestureInFlight = true
        scrollActiveStroke = if (kind == ActiveGestureKind.SCROLL && willContinue) stroke else null
        touchActiveStroke = if (kind == ActiveGestureKind.TOUCH && willContinue) stroke else null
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
                handleGestureAbortOnMain(kind, postNext = gestureDispatching)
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
            handleGestureAbortOnMain(kind, postNext = true)
        }
    }

    private fun handleGestureAbortOnMain(kind: ActiveGestureKind, postNext: Boolean) {
        gestureInFlight = false
        gestureRecoveryAttempted = false
        mainHandler.removeCallbacks(gestureCallbackTimeoutRunnable)
        when (kind) {
            ActiveGestureKind.SCROLL -> clearScrollPendingAndStroke()
            ActiveGestureKind.TOUCH -> clearActiveTouchState()
            ActiveGestureKind.NONE -> {}
        }
        val hasWork = pendingTouchCommands.isNotEmpty() ||
            (kind != ActiveGestureKind.SCROLL && (scrollPendingDxPx != 0f || scrollPendingDyPx != 0f))
        if (hasWork) {
            if (postNext) {
                mainHandler.post(continueGestureRunnable)
            } else {
                stepGestureDispatcher()
            }
        }
    }

    private fun clearActiveTouchState() {
        touchActiveStroke = null
        touchReleaseRequested = false
        touchMovedSinceDown = false
        touchHoldSettlePulseIndex = 0
        mainHandler.removeCallbacks(touchHoldSettleRunnable)
        // Drop any leading orphan Up that belonged to the aborted touch stroke, while preserving
        // any subsequent queued press (and its live target + physicalLeftDown state).
        while (pendingTouchCommands.firstOrNull() is TouchCommand.Up) {
            pendingTouchCommands.removeFirst()
        }
        if (!hasUnmatchedQueuedTouchDown()) {
            physicalLeftDown = false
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
        advanceTouchMoveBoundary()
        clearScrollPendingAndStroke()
        pendingTouchCommands.clear()
        clearActiveTouchState()
        gestureToken++
        gestureInFlight = false
        gestureRecoveryAttempted = false
        mainHandler.removeCallbacks(gestureCallbackTimeoutRunnable)
        mainHandler.removeCallbacks(continueGestureRunnable)
    }

    private fun finishSessionsOnMain(
        boundaryEpoch: Long,
        terminateActiveTouch: Boolean,
        clearPendingTouch: Boolean,
    ) {
        if (clearPendingTouch) {
            pendingTouchCommands.clear()
        }
        if (terminateActiveTouch) {
            physicalLeftDown = false
            cursorView?.setPressedFeedback(false)
            mainHandler.removeCallbacks(touchHoldSettleRunnable)
            if (touchActiveStroke != null && !touchReleaseRequested) {
                touchTargetX = touchFingerX
                touchTargetY = touchFingerY
                touchReleaseRequested = true
            }
        }
        if (scrollPendingEpoch < boundaryEpoch) {
            scrollPendingDxPx = 0f
            scrollPendingDyPx = 0f
            scrollAnchorValid = false
            scrollPendingEpoch = boundaryEpoch
            mainHandler.removeCallbacks(expirePendingScrollRunnable)
        }
        mainHandler.removeCallbacks(idleScrollLiftRunnable)
        if (scrollActiveStroke != null && scrollActiveSessionEpoch < boundaryEpoch) {
            scrollFinishRequested = true
        }
        if (!gestureInFlight) {
            stepGestureDispatcher()
        }
    }

    private fun findFocusedEditable(): AccessibilityNodeInfo? {
        val root = rootInActiveWindow ?: return null
        return root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT)
    }

    private fun appendText(text: String): Boolean =
        mutateFocusedText { existing -> existing + text }

    private fun mutateFocusedText(transform: (String) -> String): Boolean {
        val node = findFocusedEditable() ?: return false
        return try {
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

    private fun keyNameToChar(name: String, shifted: Boolean): Char? {
        if (name.startsWith("Key") && name.length == 4) {
            val ch = name[3]
            return if (shifted) ch.uppercaseChar() else ch.lowercaseChar()
        }
        if (name.startsWith("Digit") && name.length == 6) {
            val d = name[5]
            if (!shifted) return d
            return when (d) {
                '1' -> '!'
                '2' -> '@'
                '3' -> '#'
                '4' -> '$'
                '5' -> '%'
                '6' -> '^'
                '7' -> '&'
                '8' -> '*'
                '9' -> '('
                '0' -> ')'
                else -> d
            }
        }
        return when (name) {
            "Minus" -> if (shifted) '_' else '-'
            "Equal" -> if (shifted) '+' else '='
            "BracketLeft" -> if (shifted) '{' else '['
            "BracketRight" -> if (shifted) '}' else ']'
            "Backslash" -> if (shifted) '|' else '\\'
            "Semicolon" -> if (shifted) ':' else ';'
            "Quote" -> if (shifted) '"' else '\''
            "Comma" -> if (shifted) '<' else ','
            "Period" -> if (shifted) '>' else '.'
            "Slash" -> if (shifted) '?' else '/'
            "Backquote" -> if (shifted) '~' else '`'
            else -> null
        }
    }
}
