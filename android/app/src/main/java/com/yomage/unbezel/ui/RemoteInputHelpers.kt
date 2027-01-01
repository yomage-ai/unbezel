package com.yomage.unbezel.ui

import android.view.KeyEvent
import com.yomage.unbezel.RemoteScreenshotFrame
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * GPU viewport zoom, pan, and circular precision loupe parameters matching Rust
 * `unbezel_stream_hw::ViewportTransform` 1:1.
 */
internal data class ViewportTransformState(
    val zoom: Float = RemoteInputHelpers.MIN_VIEWPORT_ZOOM,
    val panX: Float = 0.5f,
    val panY: Float = 0.5f,
    val magnifierActive: Boolean = false,
    val magnifierX: Float = 0.5f,
    val magnifierY: Float = 0.5f,
    val magnifierZoom: Float = 2.2f,
) {
    fun clamped(): ViewportTransformState {
        fun clampFinite(v: Float, lo: Float, hi: Float, fallback: Float): Float =
            if (v.isFinite()) v.coerceIn(lo, hi) else fallback
        return ViewportTransformState(
            zoom = clampFinite(zoom, RemoteInputHelpers.MIN_VIEWPORT_ZOOM, RemoteInputHelpers.MAX_VIEWPORT_ZOOM, 1.0f),
            panX = clampFinite(panX, 0f, 1f, 0.5f),
            panY = clampFinite(panY, 0f, 1f, 0.5f),
            magnifierActive = magnifierActive,
            magnifierX = clampFinite(magnifierX, 0f, 1f, 0.5f),
            magnifierY = clampFinite(magnifierY, 0f, 1f, 0.5f),
            magnifierZoom = clampFinite(magnifierZoom, 1.0f, 6.0f, 2.2f),
        )
    }

    val isZoomed: Boolean
        get() = zoom > RemoteInputHelpers.MIN_VIEWPORT_ZOOM + 0.01f
}

/**
 * Exact mirror of Rust `unbezel_stream_hw::ViewportProjection` for pixel-accurate coordinate
 * inverse mapping (`DirectTouch` taps/drags/loupe) and forward mapping (keyboard auto-zoom,
 * cursor edge-following pan).
 */
internal data class ViewportProjection(
    val uScale: Float,
    val vScale: Float,
    val uOffset: Float,
    val vOffset: Float,
    val visibleUMin: Float,
    val visibleVMin: Float,
    val visibleUMax: Float,
    val visibleVMax: Float,
) {
    fun screenToSourceUv(sx: Float, sy: Float): Pair<Float, Float>? {
        if (!sx.isFinite() || !sy.isFinite()) return null
        val su = sx * uScale + uOffset
        val sv = sy * vScale + vOffset
        return if (su in 0f..1f && sv in 0f..1f) su to sv else null
    }

    fun screenToSourceUvClamped(sx: Float, sy: Float): Pair<Float, Float> {
        val su = (if (sx.isFinite()) sx else 0.5f) * uScale + uOffset
        val sv = (if (sy.isFinite()) sy else 0.5f) * vScale + vOffset
        return su.coerceIn(0f, 1f) to sv.coerceIn(0f, 1f)
    }

    fun sourceToScreenUv(su: Float, sv: Float): Pair<Float, Float> {
        val sx = if (abs(uScale) > 1e-6f) (su - uOffset) / uScale else 0.5f
        val sy = if (abs(vScale) > 1e-6f) (sv - vOffset) / vScale else 0.5f
        return sx to sy
    }
}

/** Safe logical resolution negotiated for「适配本屏尺寸」. */
internal data class AdaptiveDisplaySpec(
    val width: Int,
    val height: Int,
    val scaleFactor: Float,
)

/**
 * Exact Kotlin mirror of `crates/unbezel-core/src/mobile_gesture.rs` and `formal/usp/MobileGesture.tla`
 * enforcing `SingleActiveGesture`, `ZeroStuckButtonsOnInterrupt`, `DragAlwaysPaired`, and
 * `ViewOnlyBlocksMutation`.
 */
internal enum class MobileGestureMode {
    Pointer,
    DirectTouch,
    ;

    fun toggled(): MobileGestureMode = when (this) {
        Pointer -> DirectTouch
        DirectTouch -> Pointer
    }
}

internal enum class MobileGestureState {
    Idle,
    PendingDisambig,
    PointerMove,
    LeftDrag,
    DragLocked,
    TwoFingerScroll,
    PinchZoom,
    RightClick,
    ThreeFingerSwitch,
}

internal enum class MobileGestureInterrupt {
    SwitchMode,
    AppBackground,
    ControlEvicted,
    TargetSwitch,
    KeyboardToggle,
}

internal enum class MonitorSwitchDirection {
    Previous,
    Next,
}

internal sealed interface MobileGestureAction {
    data class PointerDelta(val dx: Float, val dy: Float) : MobileGestureAction
    data class PointerMoveAbsolute(val xNorm: Float, val yNorm: Float) : MobileGestureAction
    data class MouseButton(val button: Int, val down: Boolean) : MobileGestureAction
    data class Scroll(val dx: Float, val dy: Float) : MobileGestureAction
    data class Key(val code: String, val down: Boolean) : MobileGestureAction
    data class ViewportZoom(val zoom: Float, val focusX: Float, val focusY: Float) : MobileGestureAction
    data class ViewportPan(val dxNorm: Float, val dyNorm: Float) : MobileGestureAction
    data class SwitchMonitor(val direction: MonitorSwitchDirection) : MobileGestureAction
    data object ToggleSoftKeyboard : MobileGestureAction
    data class ModeChanged(val mode: MobileGestureMode) : MobileGestureAction
    data class ViewOnlyChanged(val viewOnly: Boolean) : MobileGestureAction
    data class InterruptCleared(val interrupt: MobileGestureInterrupt) : MobileGestureAction

    fun isRemoteMutation(): Boolean = when (this) {
        is PointerDelta, is PointerMoveAbsolute, is Scroll -> true
        is MouseButton -> down
        is Key -> down
        is ViewportZoom, is ViewportPan, is SwitchMonitor, ToggleSoftKeyboard,
        is ModeChanged, is ViewOnlyChanged, is InterruptCleared -> false
    }
}

internal class MobileGestureController(
    initialMode: MobileGestureMode = MobileGestureMode.Pointer,
) {
    private data class DisambigAnchor(
        val startedMs: Long,
        val centroidX: Float,
        val centroidY: Float,
        val initialDistance: Float,
        val initialZoom: Float,
    )

    var mode: MobileGestureMode = initialMode
        private set
    var viewOnly: Boolean = false
        private set
    var state: MobileGestureState = MobileGestureState.Idle
        private set
    var leftDown: Boolean = false
        private set
    var rightDown: Boolean = false
        private set
    var dragOpen: Boolean = false
        private set
    var viewportZoom: Float = RemoteInputHelpers.MIN_VIEWPORT_ZOOM
        private set

    private val stickyMods = LinkedHashSet<String>()
    private var disambig: DisambigAnchor? = null

    val hasStickyModifiers: Boolean
        get() = stickyMods.isNotEmpty()

    fun isStickyModifierActive(code: String): Boolean = code in stickyMods

    fun activeStickyModifiers(): Set<String> = stickyMods.toSet()

    fun syncZoom(zoom: Float) {
        if (zoom.isFinite()) {
            viewportZoom = zoom.coerceIn(RemoteInputHelpers.MIN_VIEWPORT_ZOOM, RemoteInputHelpers.MAX_VIEWPORT_ZOOM)
        }
    }

    fun startPointerMove(dx: Float, dy: Float): List<MobileGestureAction> {
        if (state != MobileGestureState.Idle && state != MobileGestureState.PointerMove) {
            return emptyList()
        }
        state = MobileGestureState.PointerMove
        disambig = null
        if (!dx.isFinite() || !dy.isFinite() || (dx == 0f && dy == 0f)) {
            return emptyList()
        }
        if (viewOnly) {
            return listOf(MobileGestureAction.ViewportPan(dx, dy))
        }
        return when (mode) {
            MobileGestureMode.Pointer -> listOf(MobileGestureAction.PointerDelta(dx, dy))
            MobileGestureMode.DirectTouch -> listOf(MobileGestureAction.PointerMoveAbsolute(dx, dy))
        }
    }

    fun beginTwoFingerDisambig(
        x1: Float,
        y1: Float,
        x2: Float,
        y2: Float,
        nowMs: Long,
    ): List<MobileGestureAction> {
        if (state != MobileGestureState.Idle && state != MobileGestureState.PointerMove) {
            return emptyList()
        }
        state = MobileGestureState.PendingDisambig
        val cx = (x1 + x2) * 0.5f
        val cy = (y1 + y2) * 0.5f
        val dist = hypot((x2 - x1).toDouble(), (y2 - y1).toDouble()).toFloat().coerceAtLeast(1f)
        disambig = DisambigAnchor(
            startedMs = nowMs,
            centroidX = cx,
            centroidY = cy,
            initialDistance = dist,
            initialZoom = viewportZoom,
        )
        return emptyList()
    }

    /**
     * Classifies 2-finger motion within the strict 80 ms disambiguation window
     * (`crates/unbezel-core/src/mobile_gesture.rs::update_two_finger_disambig`).
     */
    fun updateTwoFingerDisambig(
        x1: Float,
        y1: Float,
        x2: Float,
        y2: Float,
        nowMs: Long,
        viewportWidthPx: Float = 1f,
        viewportHeightPx: Float = 1f,
    ): List<MobileGestureAction> {
        if (state != MobileGestureState.PendingDisambig) return emptyList()
        val anchor = disambig ?: return emptyList()
        val cx = (x1 + x2) * 0.5f
        val cy = (y1 + y2) * 0.5f
        val curDist = hypot((x2 - x1).toDouble(), (y2 - y1).toDouble()).toFloat().coerceAtLeast(1f)
        val spreadDelta = abs(curDist - anchor.initialDistance)
        val spreadRatio = spreadDelta / anchor.initialDistance.coerceAtLeast(24f)
        val dx = cx - anchor.centroidX
        val dy = cy - anchor.centroidY
        val centroidDist = hypot(dx.toDouble(), dy.toDouble()).toFloat()
        val elapsed = (nowMs - anchor.startedMs).coerceAtLeast(0L)
        val fx = (cx / viewportWidthPx.coerceAtLeast(1f)).coerceIn(0f, 1f)
        val fy = (cy / viewportHeightPx.coerceAtLeast(1f)).coerceIn(0f, 1f)

        // Spread rate dominates centroid travel -> PinchZoom (allowed in view_only).
        if (spreadRatio >= RemoteInputHelpers.PINCH_SPREAD_RATIO_THRESHOLD &&
            spreadDelta > centroidDist * 0.65f
        ) {
            val targetZoom = anchor.initialZoom * (curDist / anchor.initialDistance)
            return resolvePinchZoom(targetZoom, fx, fy)
        }

        // Centroid displacement dominates with stable spread -> TwoFingerScroll (pan in view_only).
        if (centroidDist >= RemoteInputHelpers.SCROLL_CENTROID_THRESHOLD_PX &&
            spreadRatio < RemoteInputHelpers.PINCH_SPREAD_RATIO_THRESHOLD
        ) {
            if (viewOnly) {
                return listOf(MobileGestureAction.ViewportPan(dx, dy))
            }
            return resolveTwoFingerScroll(dx, dy)
        }

        // After the 80 ms deadline, break close ties deterministically.
        if (elapsed >= RemoteInputHelpers.DISAMBIG_WINDOW_MS) {
            if (spreadDelta > centroidDist && spreadDelta > 2f) {
                val targetZoom = anchor.initialZoom * (curDist / anchor.initialDistance)
                return resolvePinchZoom(targetZoom, fx, fy)
            }
            if (centroidDist > 2f) {
                if (viewOnly) {
                    return listOf(MobileGestureAction.ViewportPan(dx, dy))
                }
                return resolveTwoFingerScroll(dx, dy)
            }
        }
        return emptyList()
    }

    fun resolveTwoFingerScroll(dx: Float, dy: Float): List<MobileGestureAction> {
        if (state != MobileGestureState.PendingDisambig || viewOnly) return emptyList()
        state = MobileGestureState.TwoFingerScroll
        disambig = null
        return if (dx.isFinite() && dy.isFinite() && (dx != 0f || dy != 0f)) {
            listOf(MobileGestureAction.Scroll(dx, dy))
        } else {
            emptyList()
        }
    }

    fun updateTwoFingerScroll(dx: Float, dy: Float): List<MobileGestureAction> {
        if (state != MobileGestureState.TwoFingerScroll || viewOnly) return emptyList()
        return if (dx.isFinite() && dy.isFinite() && (dx != 0f || dy != 0f)) {
            listOf(MobileGestureAction.Scroll(dx, dy))
        } else {
            emptyList()
        }
    }

    fun resolvePinchZoom(targetZoom: Float, focusX: Float, focusY: Float): List<MobileGestureAction> {
        if (state != MobileGestureState.PendingDisambig) return emptyList()
        state = MobileGestureState.PinchZoom
        disambig = null
        return applyZoom(targetZoom, focusX, focusY)
    }

    fun updatePinchZoom(targetZoom: Float, focusX: Float, focusY: Float): List<MobileGestureAction> {
        if (state != MobileGestureState.PinchZoom) return emptyList()
        return applyZoom(targetZoom, focusX, focusY)
    }

    private fun applyZoom(targetZoom: Float, focusX: Float, focusY: Float): List<MobileGestureAction> {
        val clamped = if (targetZoom.isFinite()) {
            targetZoom.coerceIn(RemoteInputHelpers.MIN_VIEWPORT_ZOOM, RemoteInputHelpers.MAX_VIEWPORT_ZOOM)
        } else {
            viewportZoom
        }
        val fx = if (focusX.isFinite()) focusX.coerceIn(0f, 1f) else 0.5f
        val fy = if (focusY.isFinite()) focusY.coerceIn(0f, 1f) else 0.5f
        viewportZoom = clamped
        return listOf(MobileGestureAction.ViewportZoom(clamped, fx, fy))
    }

    fun resolveRightClick(): List<MobileGestureAction> {
        if (state != MobileGestureState.PendingDisambig || viewOnly) return emptyList()
        state = MobileGestureState.RightClick
        disambig = null
        rightDown = true
        return listOf(MobileGestureAction.MouseButton(button = 1, down = true))
    }

    fun directLongPressRightClick(heldMs: Long): List<MobileGestureAction> {
        if (mode != MobileGestureMode.DirectTouch ||
            viewOnly ||
            heldMs < RemoteInputHelpers.DIRECT_LONG_PRESS_RIGHT_CLICK_MS ||
            (state != MobileGestureState.Idle && state != MobileGestureState.PointerMove)
        ) {
            return emptyList()
        }
        state = MobileGestureState.RightClick
        disambig = null
        rightDown = true
        return listOf(MobileGestureAction.MouseButton(button = 1, down = true))
    }

    fun startLeftDrag(): List<MobileGestureAction> {
        if ((state != MobileGestureState.Idle && state != MobileGestureState.PointerMove) || viewOnly) {
            return emptyList()
        }
        state = MobileGestureState.LeftDrag
        disambig = null
        leftDown = true
        dragOpen = true
        return listOf(MobileGestureAction.MouseButton(button = 0, down = true))
    }

    fun lockDrag(): List<MobileGestureAction> {
        if (state != MobileGestureState.LeftDrag) return emptyList()
        state = MobileGestureState.DragLocked
        return emptyList()
    }

    fun endDrag(): List<MobileGestureAction> {
        if (state != MobileGestureState.LeftDrag && state != MobileGestureState.DragLocked) {
            return emptyList()
        }
        state = MobileGestureState.Idle
        dragOpen = false
        disambig = null
        return if (leftDown) {
            leftDown = false
            listOf(MobileGestureAction.MouseButton(button = 0, down = false))
        } else {
            emptyList()
        }
    }

    fun threeFingerSwipeMonitor(dxPx: Float): List<MobileGestureAction> {
        if (!dxPx.isFinite() || abs(dxPx) < RemoteInputHelpers.THREE_FINGER_SWIPE_THRESHOLD_PX) {
            return emptyList()
        }
        if (state != MobileGestureState.Idle &&
            state != MobileGestureState.PendingDisambig &&
            state != MobileGestureState.PointerMove &&
            state != MobileGestureState.ThreeFingerSwitch
        ) {
            return emptyList()
        }
        state = MobileGestureState.ThreeFingerSwitch
        disambig = null
        val dir = if (dxPx > 0f) MonitorSwitchDirection.Next else MonitorSwitchDirection.Previous
        return listOf(MobileGestureAction.SwitchMonitor(dir))
    }

    fun threeFingerTapToggleKeyboard(): List<MobileGestureAction> {
        if (state == MobileGestureState.Idle ||
            state == MobileGestureState.PendingDisambig ||
            state == MobileGestureState.PointerMove ||
            state == MobileGestureState.ThreeFingerSwitch
        ) {
            state = MobileGestureState.Idle
            disambig = null
            return listOf(MobileGestureAction.ToggleSoftKeyboard)
        }
        return emptyList()
    }

    fun gestureLift(): List<MobileGestureAction> {
        if (state == MobileGestureState.LeftDrag || state == MobileGestureState.DragLocked) {
            return emptyList()
        }
        state = MobileGestureState.Idle
        disambig = null
        return if (rightDown) {
            rightDown = false
            listOf(MobileGestureAction.MouseButton(button = 1, down = false))
        } else {
            emptyList()
        }
    }

    fun tapClick(button: Int): List<MobileGestureAction> {
        if (viewOnly || (state != MobileGestureState.Idle && state != MobileGestureState.PointerMove)) {
            return emptyList()
        }
        state = MobileGestureState.Idle
        disambig = null
        return listOf(
            MobileGestureAction.MouseButton(button = button, down = true),
            MobileGestureAction.MouseButton(button = button, down = false),
        )
    }

    fun toggleStickyModifier(code: String): List<MobileGestureAction> {
        if (viewOnly) return emptyList()
        val down = if (code in stickyMods) {
            stickyMods.remove(code)
            false
        } else {
            stickyMods.add(code)
            true
        }
        return listOf(MobileGestureAction.Key(code = code, down = down))
    }

    fun setViewOnly(nextViewOnly: Boolean): List<MobileGestureAction> {
        if (viewOnly == nextViewOnly) return emptyList()
        viewOnly = nextViewOnly
        val actions = mutableListOf<MobileGestureAction>()
        if (nextViewOnly) {
            if (state != MobileGestureState.PinchZoom) {
                state = MobileGestureState.Idle
            }
            disambig = null
            dragOpen = false
            releaseHeldInputsInto(actions)
        }
        actions.add(MobileGestureAction.ViewOnlyChanged(nextViewOnly))
        return actions
    }

    fun interrupt(interrupt: MobileGestureInterrupt): List<MobileGestureAction> {
        val actions = mutableListOf<MobileGestureAction>()
        state = MobileGestureState.Idle
        disambig = null
        dragOpen = false
        releaseHeldInputsInto(actions)
        if (interrupt == MobileGestureInterrupt.SwitchMode) {
            mode = mode.toggled()
            actions.add(MobileGestureAction.ModeChanged(mode))
        }
        actions.add(MobileGestureAction.InterruptCleared(interrupt))
        return actions
    }

    fun setMode(nextMode: MobileGestureMode): List<MobileGestureAction> {
        if (mode == nextMode) return emptyList()
        return interrupt(MobileGestureInterrupt.SwitchMode)
    }

    private fun releaseHeldInputsInto(actions: MutableList<MobileGestureAction>) {
        if (leftDown) {
            leftDown = false
            actions.add(MobileGestureAction.MouseButton(button = 0, down = false))
        }
        if (rightDown) {
            rightDown = false
            actions.add(MobileGestureAction.MouseButton(button = 1, down = false))
        }
        if (stickyMods.isNotEmpty()) {
            val ordered = listOf("ControlLeft", "AltLeft", "ShiftLeft", "MetaLeft")
            for (code in ordered) {
                if (stickyMods.remove(code)) {
                    actions.add(MobileGestureAction.Key(code = code, down = false))
                }
            }
            for (extra in stickyMods.toList()) {
                stickyMods.remove(extra)
                actions.add(MobileGestureAction.Key(code = extra, down = false))
            }
        }
    }
}

/** Pure helpers for low-latency UU remote gestures, viewport projection, hardware keyboard, and escape chords. */
internal object RemoteInputHelpers {
    const val DOUBLE_ESCAPE_WINDOW_MS = 400L
    const val DISAMBIG_WINDOW_MS = 80L
    const val MIN_VIEWPORT_ZOOM = 1.0f
    const val MAX_VIEWPORT_ZOOM = 4.0f
    const val PINCH_SPREAD_RATIO_THRESHOLD = 0.08f
    const val SCROLL_CENTROID_THRESHOLD_PX = 8.0f
    const val THREE_FINGER_SWIPE_THRESHOLD_PX = 42.0f
    const val POINTER_LONG_PRESS_DRAG_MS = 320L
    const val DIRECT_LONG_PRESS_RIGHT_CLICK_MS = 400L
    const val DOUBLE_TAP_WINDOW_MS = 280L
    const val HUD_AUTO_HIDE_MS = 2_500L

    /**
     * Enforces DESIGN.md + `MobileLifecycle.tla::FirstFrameGate`: interactive input stays locked
     * until the current target route has delivered a confirmed frame for the active session
     * (either via zero-copy GPU Surface `stream_frame_meta` OR legacy CPU/PNG frame) and is
     * neither connecting nor waking.
     */
    fun canControlRemote(
        activeRoute: String?,
        viewOnly: Boolean,
        interactive: Boolean,
        streamConnecting: Boolean,
        streamWaking: Boolean,
        streamSessionId: Long,
        frame: RemoteScreenshotFrame?,
        remoteFrameSeq: Long,
        videoSurfaceAttached: Boolean = false,
        streamActive: Boolean = false,
        remoteHasFrame: Boolean = false,
    ): Boolean {
        if (activeRoute == null || viewOnly || !interactive || streamConnecting || streamWaking) {
            return false
        }
        if (remoteFrameSeq <= 0L) return false
        // Zero-copy GPU SurfaceView path: `stream_frame_meta` confirms first decoded frame with
        // zero CPU RGBA bitmap copy (`frame == null`).
        if (videoSurfaceAttached && streamActive && remoteHasFrame) {
            return true
        }
        if (frame == null || frame.route != activeRoute) {
            return false
        }
        return if (frame.isUspLive) {
            streamSessionId == 0L || frame.sessionId == 0L || frame.sessionId == streamSessionId
        } else {
            frame.frameSeq == remoteFrameSeq
        }
    }

    /**
     * Exact Kotlin mirror of Rust `ViewportTransform::compute_projection`.
     */
    fun computeViewportProjection(
        transform: ViewportTransformState,
        srcWidth: Int,
        srcHeight: Int,
        dstWidth: Int,
        dstHeight: Int,
    ): ViewportProjection {
        val s = transform.clamped()
        val sw = srcWidth.coerceAtLeast(1).toFloat()
        val sh = srcHeight.coerceAtLeast(1).toFloat()
        val dw = dstWidth.coerceAtLeast(1).toFloat()
        val dh = dstHeight.coerceAtLeast(1).toFloat()

        val baseScale = min(dw / sw, dh / sh)
        val effScale = baseScale * s.zoom
        val uScale = dw / (sw * effScale)
        val vScale = dh / (sh * effScale)

        val uOffset = if (uScale >= 1f) {
            0.5f * (1f - uScale)
        } else {
            s.panX * (1f - uScale)
        }
        val vOffset = if (vScale >= 1f) {
            0.5f * (1f - vScale)
        } else {
            s.panY * (1f - vScale)
        }
        return ViewportProjection(
            uScale = uScale,
            vScale = vScale,
            uOffset = uOffset,
            vOffset = vOffset,
            visibleUMin = uOffset.coerceIn(0f, 1f),
            visibleVMin = vOffset.coerceIn(0f, 1f),
            visibleUMax = (uOffset + uScale).coerceIn(0f, 1f),
            visibleVMax = (vOffset + vScale).coerceIn(0f, 1f),
        )
    }

    /**
     * Adjusts `panX`/`panY` smoothly when `zoom > 1.0x` and the remote cursor nears the edge of
     * the currently visible sub-viewport, keeping the hardware cursor comfortably inside view.
     */
    fun followCursorAtEdge(
        current: ViewportTransformState,
        cursorNormX: Float,
        cursorNormY: Float,
        srcWidth: Int,
        srcHeight: Int,
        dstWidth: Int,
        dstHeight: Int,
        marginRatio: Float = 0.14f,
    ): ViewportTransformState {
        if (!current.isZoomed) return current
        val proj = computeViewportProjection(current, srcWidth, srcHeight, dstWidth, dstHeight)
        var panX = current.panX
        var panY = current.panY
        val cx = cursorNormX.coerceIn(0f, 1f)
        val cy = cursorNormY.coerceIn(0f, 1f)

        if (proj.uScale < 0.999f) {
            val marginU = proj.uScale * marginRatio
            val leftEdge = proj.uOffset + marginU
            val rightEdge = proj.uOffset + proj.uScale - marginU
            val denom = (1f - proj.uScale).coerceAtLeast(1e-4f)
            if (cx < leftEdge) {
                val targetOffset = (cx - marginU).coerceIn(0f, 1f - proj.uScale)
                panX = (targetOffset / denom).coerceIn(0f, 1f)
            } else if (cx > rightEdge) {
                val targetOffset = (cx + marginU - proj.uScale).coerceIn(0f, 1f - proj.uScale)
                panX = (targetOffset / denom).coerceIn(0f, 1f)
            }
        }
        if (proj.vScale < 0.999f) {
            val marginV = proj.vScale * marginRatio
            val topEdge = proj.vOffset + marginV
            val bottomEdge = proj.vOffset + proj.vScale - marginV
            val denom = (1f - proj.vScale).coerceAtLeast(1e-4f)
            if (cy < topEdge) {
                val targetOffset = (cy - marginV).coerceIn(0f, 1f - proj.vScale)
                panY = (targetOffset / denom).coerceIn(0f, 1f)
            } else if (cy > bottomEdge) {
                val targetOffset = (cy + marginV - proj.vScale).coerceIn(0f, 1f - proj.vScale)
                panY = (targetOffset / denom).coerceIn(0f, 1f)
            }
        }
        return current.copy(panX = panX, panY = panY).clamped()
    }

    /**
     * Computes a ~2.0x zoomed viewport centered on the remote cursor positioned inside the
     * visible band above the soft keyboard (`visibleBandCenterScreenY` defaults to 0.30).
     */
    fun computeKeyboardFocusViewport(
        cursorNormX: Float,
        cursorNormY: Float,
        srcWidth: Int,
        srcHeight: Int,
        dstWidth: Int,
        dstHeight: Int,
        targetZoom: Float = 2.0f,
        visibleBandCenterScreenY: Float = 0.30f,
    ): ViewportTransformState {
        val zoom = targetZoom.coerceIn(MIN_VIEWPORT_ZOOM, MAX_VIEWPORT_ZOOM)
        val probe = computeViewportProjection(
            ViewportTransformState(zoom = zoom, panX = 0.5f, panY = 0.5f),
            srcWidth = srcWidth,
            srcHeight = srcHeight,
            dstWidth = dstWidth,
            dstHeight = dstHeight,
        )
        val cx = cursorNormX.coerceIn(0f, 1f)
        val cy = cursorNormY.coerceIn(0f, 1f)
        val panX = if (probe.uScale < 0.999f) {
            val uOff = (cx - 0.5f * probe.uScale).coerceIn(0f, 1f - probe.uScale)
            (uOff / (1f - probe.uScale)).coerceIn(0f, 1f)
        } else {
            0.5f
        }
        val panY = if (probe.vScale < 0.999f) {
            val vOff = (cy - visibleBandCenterScreenY.coerceIn(0.15f, 0.5f) * probe.vScale)
                .coerceIn(0f, 1f - probe.vScale)
            (vOff / (1f - probe.vScale)).coerceIn(0f, 1f)
        } else {
            0.5f
        }
        return ViewportTransformState(zoom = zoom, panX = panX, panY = panY).clamped()
    }

    /**
     * Computes a pinch-to-zoom viewport transform keeping the source point under normalized screen
     * anchor `(anchorScreenX, anchorScreenY)` fixed while transitioning from [current] to [nextZoom].
     */
    fun computeAnchoredZoomTransform(
        current: ViewportTransformState,
        nextZoom: Float,
        anchorScreenX: Float,
        anchorScreenY: Float,
        panDeltaScreenX: Float,
        panDeltaScreenY: Float,
        srcWidth: Int,
        srcHeight: Int,
        dstWidth: Int,
        dstHeight: Int,
    ): ViewportTransformState {
        val clampedZoom = nextZoom.coerceIn(MIN_VIEWPORT_ZOOM, MAX_VIEWPORT_ZOOM)
        if (clampedZoom <= MIN_VIEWPORT_ZOOM + 0.01f) {
            return current.copy(zoom = MIN_VIEWPORT_ZOOM, panX = 0.5f, panY = 0.5f).clamped()
        }
        val prevProj = computeViewportProjection(current, srcWidth, srcHeight, dstWidth, dstHeight)
        val sx = anchorScreenX.coerceIn(0f, 1f)
        val sy = anchorScreenY.coerceIn(0f, 1f)
        val (anchorU, anchorV) = prevProj.screenToSourceUvClamped(sx, sy)

        val nextProbe = computeViewportProjection(
            current.copy(zoom = clampedZoom),
            srcWidth = srcWidth,
            srcHeight = srcHeight,
            dstWidth = dstWidth,
            dstHeight = dstHeight,
        )
        val targetScreenX = (sx + panDeltaScreenX).coerceIn(0f, 1f)
        val targetScreenY = (sy + panDeltaScreenY).coerceIn(0f, 1f)

        val panX = if (nextProbe.uScale < 0.999f) {
            val desiredUOffset = (anchorU - targetScreenX * nextProbe.uScale).coerceIn(0f, 1f - nextProbe.uScale)
            (desiredUOffset / (1f - nextProbe.uScale)).coerceIn(0f, 1f)
        } else {
            0.5f
        }
        val panY = if (nextProbe.vScale < 0.999f) {
            val desiredVOffset = (anchorV - targetScreenY * nextProbe.vScale).coerceIn(0f, 1f - nextProbe.vScale)
            (desiredVOffset / (1f - nextProbe.vScale)).coerceIn(0f, 1f)
        } else {
            0.5f
        }
        return current.copy(zoom = clampedZoom, panX = panX, panY = panY).clamped()
    }

    /**
     * Phone-safe aspect-clamped logical resolution negotiation for「适配本屏尺寸」.
     *
     * - On **phones** (`!isTablet`), NEVER sends narrow portrait dimensions! Always negotiates a
     *   safe landscape ~16:9 HiDPI logical desktop resolution (`1280×720` / `1600×900` / `1920×1080`)
     *   clamped to safe aspect bounds `[1.60, 1.85]` so desktop apps remain readable and usable.
     * - On **tablets** (`isTablet`), preserves the native tablet aspect ratio clamped to safe
     *   desktop bounds.
     */
    fun computeSafeAdaptiveDisplay(
        viewportWidthDp: Int,
        viewportHeightDp: Int,
        density: Float,
        isTablet: Boolean,
    ): AdaptiveDisplaySpec {
        val safeDensity = density.coerceIn(1f, 3f)
        val wDp = viewportWidthDp.coerceAtLeast(320)
        val hDp = viewportHeightDp.coerceAtLeast(320)
        if (!isTablet) {
            val longPx = (max(wDp, hDp) * safeDensity).roundToInt()
            val (logicalW, logicalH) = when {
                longPx >= 2400 -> 1920 to 1080
                longPx >= 1800 -> 1600 to 900
                else -> 1280 to 720
            }
            return AdaptiveDisplaySpec(
                width = logicalW,
                height = logicalH,
                scaleFactor = 2.0f.coerceAtMost(safeDensity),
            )
        }
        // Tablet: preserve native aspect ratio while enforcing sane desktop minimums.
        val rawAspect = wDp.toFloat() / hDp.toFloat()
        val aspect = rawAspect.coerceIn(0.65f, 2.2f)
        val targetLong = (max(wDp, hDp) * min(safeDensity, 2.0f)).roundToInt().coerceIn(1280, 2560)
        val (outW, outH) = if (aspect >= 1f) {
            val w = (targetLong / 2) * 2
            val h = ((w / aspect).roundToInt().coerceAtLeast(720) / 2) * 2
            w to h
        } else {
            val h = (targetLong / 2) * 2
            val w = ((h * aspect).roundToInt().coerceAtLeast(720) / 2) * 2
            w to h
        }
        return AdaptiveDisplaySpec(
            width = outW,
            height = outH,
            scaleFactor = safeDensity.coerceIn(1f, 2f),
        )
    }

    /**
     * Converts touch drag deltas in viewport pixels into smooth accelerated relative remote cursor
     * deltas (logical desktop pixels) for UU-style Pointer mode (`nativeSendPointerDelta`).
     */
    fun scalePointerDelta(
        dxPx: Float,
        dyPx: Float,
        viewportWidthPx: Float,
        viewportHeightPx: Float,
        remoteLogicalWidth: Float,
        remoteLogicalHeight: Float,
        zoom: Float = 1.0f,
        sensitivity: Float = 1.28f,
    ): Pair<Float, Float> {
        val vw = viewportWidthPx.coerceAtLeast(1f)
        val vh = viewportHeightPx.coerceAtLeast(1f)
        val rw = remoteLogicalWidth.takeIf { it > 10f } ?: 1920f
        val rh = remoteLogicalHeight.takeIf { it > 10f } ?: 1080f
        val speed = hypot(dxPx.toDouble(), dyPx.toDouble()).toFloat()
        val accel = when {
            speed < 3.5f -> 0.68f
            speed > 26f -> 1.45f
            else -> 1.0f
        }
        val zoomFactor = 1f / zoom.coerceIn(MIN_VIEWPORT_ZOOM, MAX_VIEWPORT_ZOOM)
        val scale = (max(rw / vw, rh / vh)).coerceIn(0.8f, 3.2f) * sensitivity * accel * zoomFactor
        return (dxPx * scale) to (dyPx * scale)
    }

    /**
     * Applies relative touch drag deltas in viewport pixels to normalized `(0..1)` remote cursor
     * coordinates with mild pointer acceleration so fine adjustments stay accurate while fast swipes
     * traverse wide desktop monitors smoothly.
     */
    fun applyTrackpadDelta(
        cursorX: Float,
        cursorY: Float,
        dxPx: Float,
        dyPx: Float,
        viewportWidthPx: Float,
        viewportHeightPx: Float,
        sensitivity: Float = 1.35f,
    ): Pair<Float, Float> {
        val w = viewportWidthPx.coerceAtLeast(1f)
        val h = viewportHeightPx.coerceAtLeast(1f)
        val speed = hypot(dxPx.toDouble(), dyPx.toDouble()).toFloat()
        val gain = sensitivity * when {
            speed < 4f -> 0.72f
            speed > 28f -> 1.35f
            else -> 1.0f
        }
        val nx = (cursorX + (dxPx * gain) / w).coerceIn(0f, 1f)
        val ny = (cursorY + (dyPx * gain) / h).coerceIn(0f, 1f)
        return nx to ny
    }

    /**
     * Maps a single printable ASCII character to `(canonicalKeyCode, needsShift)` so the secure
     * lock-screen unlock bar can type passwords key-by-key via standard keycodes without IME
     * suggestions or clipboard leaks.
     */
    fun mapAsciiCharToKeyCode(ch: Char): Pair<String, Boolean>? = when (ch) {
        in 'a'..'z' -> "Key${ch.uppercaseChar()}" to false
        in 'A'..'Z' -> "Key$ch" to true
        in '0'..'9' -> "Digit$ch" to false
        ' ' -> "Space" to false
        '-' -> "Minus" to false
        '_' -> "Minus" to true
        '=' -> "Equal" to false
        '+' -> "Equal" to true
        '[' -> "BracketLeft" to false
        '{' -> "BracketLeft" to true
        ']' -> "BracketRight" to false
        '}' -> "BracketRight" to true
        '\\' -> "Backslash" to false
        '|' -> "Backslash" to true
        ';' -> "Semicolon" to false
        ':' -> "Semicolon" to true
        '\'' -> "Quote" to false
        '"' -> "Quote" to true
        '`' -> "Grave" to false
        '~' -> "Grave" to true
        ',' -> "Comma" to false
        '<' -> "Comma" to true
        '.' -> "Period" to false
        '>' -> "Period" to true
        '/' -> "Slash" to false
        '?' -> "Slash" to true
        '!' -> "Digit1" to true
        '@' -> "Digit2" to true
        '#' -> "Digit3" to true
        '$' -> "Digit4" to true
        '%' -> "Digit5" to true
        '^' -> "Digit6" to true
        '&' -> "Digit7" to true
        '*' -> "Digit8" to true
        '(' -> "Digit9" to true
        ')' -> "Digit0" to true
        '\n', '\r' -> "Enter" to false
        '\t' -> "Tab" to false
        else -> null
    }

    /** Tracks consecutive Escape presses within [windowMs] (`Esc × 2` release/exit). */
    class DoubleEscapeDetector(private val windowMs: Long = DOUBLE_ESCAPE_WINDOW_MS) {
        private var lastEscapeAtMs: Long = -1L

        fun onEscapePressed(nowMs: Long): Boolean {
            val triggered = lastEscapeAtMs >= 0L && (nowMs - lastEscapeAtMs) in 0L..windowMs
            lastEscapeAtMs = if (triggered) -1L else nowMs
            return triggered
        }

        fun reset() {
            lastEscapeAtMs = -1L
        }
    }

    /** Maps an Android hardware [KeyEvent] keyCode to canonical Rust `unbezel_core::KeyCode` name. */
    fun mapAndroidKeyCodeToCanonical(keyCode: Int): String? = when (keyCode) {
        KeyEvent.KEYCODE_A -> "KeyA"
        KeyEvent.KEYCODE_B -> "KeyB"
        KeyEvent.KEYCODE_C -> "KeyC"
        KeyEvent.KEYCODE_D -> "KeyD"
        KeyEvent.KEYCODE_E -> "KeyE"
        KeyEvent.KEYCODE_F -> "KeyF"
        KeyEvent.KEYCODE_G -> "KeyG"
        KeyEvent.KEYCODE_H -> "KeyH"
        KeyEvent.KEYCODE_I -> "KeyI"
        KeyEvent.KEYCODE_J -> "KeyJ"
        KeyEvent.KEYCODE_K -> "KeyK"
        KeyEvent.KEYCODE_L -> "KeyL"
        KeyEvent.KEYCODE_M -> "KeyM"
        KeyEvent.KEYCODE_N -> "KeyN"
        KeyEvent.KEYCODE_O -> "KeyO"
        KeyEvent.KEYCODE_P -> "KeyP"
        KeyEvent.KEYCODE_Q -> "KeyQ"
        KeyEvent.KEYCODE_R -> "KeyR"
        KeyEvent.KEYCODE_S -> "KeyS"
        KeyEvent.KEYCODE_T -> "KeyT"
        KeyEvent.KEYCODE_U -> "KeyU"
        KeyEvent.KEYCODE_V -> "KeyV"
        KeyEvent.KEYCODE_W -> "KeyW"
        KeyEvent.KEYCODE_X -> "KeyX"
        KeyEvent.KEYCODE_Y -> "KeyY"
        KeyEvent.KEYCODE_Z -> "KeyZ"
        KeyEvent.KEYCODE_0 -> "Digit0"
        KeyEvent.KEYCODE_1 -> "Digit1"
        KeyEvent.KEYCODE_2 -> "Digit2"
        KeyEvent.KEYCODE_3 -> "Digit3"
        KeyEvent.KEYCODE_4 -> "Digit4"
        KeyEvent.KEYCODE_5 -> "Digit5"
        KeyEvent.KEYCODE_6 -> "Digit6"
        KeyEvent.KEYCODE_7 -> "Digit7"
        KeyEvent.KEYCODE_8 -> "Digit8"
        KeyEvent.KEYCODE_9 -> "Digit9"
        KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> "Enter"
        KeyEvent.KEYCODE_ESCAPE -> "Escape"
        KeyEvent.KEYCODE_DEL -> "Backspace"
        KeyEvent.KEYCODE_FORWARD_DEL -> "Delete"
        KeyEvent.KEYCODE_TAB -> "Tab"
        KeyEvent.KEYCODE_SPACE -> "Space"
        KeyEvent.KEYCODE_MINUS, KeyEvent.KEYCODE_NUMPAD_SUBTRACT -> "Minus"
        KeyEvent.KEYCODE_EQUALS, KeyEvent.KEYCODE_NUMPAD_EQUALS -> "Equal"
        KeyEvent.KEYCODE_LEFT_BRACKET -> "BracketLeft"
        KeyEvent.KEYCODE_RIGHT_BRACKET -> "BracketRight"
        KeyEvent.KEYCODE_BACKSLASH -> "Backslash"
        KeyEvent.KEYCODE_SEMICOLON -> "Semicolon"
        KeyEvent.KEYCODE_APOSTROPHE -> "Quote"
        KeyEvent.KEYCODE_GRAVE -> "Grave"
        KeyEvent.KEYCODE_COMMA, KeyEvent.KEYCODE_NUMPAD_COMMA -> "Comma"
        KeyEvent.KEYCODE_PERIOD, KeyEvent.KEYCODE_NUMPAD_DOT -> "Period"
        KeyEvent.KEYCODE_SLASH, KeyEvent.KEYCODE_NUMPAD_DIVIDE -> "Slash"
        KeyEvent.KEYCODE_CAPS_LOCK -> "CapsLock"
        KeyEvent.KEYCODE_DPAD_UP -> "ArrowUp"
        KeyEvent.KEYCODE_DPAD_DOWN -> "ArrowDown"
        KeyEvent.KEYCODE_DPAD_LEFT -> "ArrowLeft"
        KeyEvent.KEYCODE_DPAD_RIGHT -> "ArrowRight"
        KeyEvent.KEYCODE_MOVE_HOME -> "Home"
        KeyEvent.KEYCODE_MOVE_END -> "End"
        KeyEvent.KEYCODE_PAGE_UP -> "PageUp"
        KeyEvent.KEYCODE_PAGE_DOWN -> "PageDown"
        KeyEvent.KEYCODE_INSERT -> "Insert"
        KeyEvent.KEYCODE_CTRL_LEFT -> "ControlLeft"
        KeyEvent.KEYCODE_CTRL_RIGHT -> "ControlRight"
        KeyEvent.KEYCODE_ALT_LEFT -> "AltLeft"
        KeyEvent.KEYCODE_ALT_RIGHT -> "AltRight"
        KeyEvent.KEYCODE_SHIFT_LEFT -> "ShiftLeft"
        KeyEvent.KEYCODE_SHIFT_RIGHT -> "ShiftRight"
        KeyEvent.KEYCODE_META_LEFT -> "MetaLeft"
        KeyEvent.KEYCODE_META_RIGHT -> "MetaRight"
        KeyEvent.KEYCODE_F1 -> "F1"
        KeyEvent.KEYCODE_F2 -> "F2"
        KeyEvent.KEYCODE_F3 -> "F3"
        KeyEvent.KEYCODE_F4 -> "F4"
        KeyEvent.KEYCODE_F5 -> "F5"
        KeyEvent.KEYCODE_F6 -> "F6"
        KeyEvent.KEYCODE_F7 -> "F7"
        KeyEvent.KEYCODE_F8 -> "F8"
        KeyEvent.KEYCODE_F9 -> "F9"
        KeyEvent.KEYCODE_F10 -> "F10"
        KeyEvent.KEYCODE_F11 -> "F11"
        KeyEvent.KEYCODE_F12 -> "F12"
        else -> null
    }
}
