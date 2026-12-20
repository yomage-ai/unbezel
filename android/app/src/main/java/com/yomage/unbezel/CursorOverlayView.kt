package com.yomage.unbezel

import android.animation.ValueAnimator
import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.view.View
import android.view.ViewTreeObserver
import android.view.animation.DecelerateInterpolator
import androidx.core.view.isVisible

/**
 * Crisp Cobalt Blue (#284EF5) pointer arrow sprite backed by a hardware layer, with a subtle
 * cobalt press/click ripple ring centered on the hotspot for immediate tactile feedback.
 */
class CursorOverlayView(context: Context) : View(context), ViewTreeObserver.OnPreDrawListener {
    private val density = resources.displayMetrics.density
    private val fillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#284EF5")
        style = Paint.Style.FILL
    }
    private val strokePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.WHITE
        style = Paint.Style.STROKE
        strokeWidth = 2.0f * density
        strokeJoin = Paint.Join.ROUND
    }
    private val pressRingPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#284EF5")
        style = Paint.Style.STROKE
        strokeWidth = 2.2f * density
    }
    private val pressFillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#284EF5")
        style = Paint.Style.FILL
    }

    // Reserve padding around the hotspot so the click ripple never clips.
    val hotspotOffsetPx: Float = 14f * density
    val spriteSizePx: Int = (46f * density).toInt()
    private val overlayOrigin = IntArray(2)
    private var screenX = 0f
    private var screenY = 0f

    private val arrowPath = Path().apply {
        val s = density
        val pad = hotspotOffsetPx
        moveTo(pad, pad)
        lineTo(pad, pad + 21f * s)
        lineTo(pad + 5.5f * s, pad + 16.5f * s)
        lineTo(pad + 9.2f * s, pad + 24f * s)
        lineTo(pad + 12.2f * s, pad + 22.5f * s)
        lineTo(pad + 8.5f * s, pad + 15f * s)
        lineTo(pad + 15f * s, pad + 15f * s)
        close()
    }

    private var pressed: Boolean = false
    private var rippleProgress: Float = 0f
    private var rippleAnimator: ValueAnimator? = null

    init {
        setLayerType(LAYER_TYPE_HARDWARE, null)
        visibility = INVISIBLE
    }

    fun moveToScreen(xPx: Float, yPx: Float) {
        screenX = xPx
        screenY = yPx
        alignHotspot()
    }

    private fun alignHotspot() {
        val overlay = parent as? View ?: return
        // GestureDescription takes screen pixels. The overlay may start below a
        // system bar or beside a cutout. View.x/y also account for the child's
        // layout position (e.g. an RTL FrameLayout).
        overlay.getLocationOnScreen(overlayOrigin)
        x = screenX - overlayOrigin[0] - hotspotOffsetPx
        y = screenY - overlayOrigin[1] - hotspotOffsetPx
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        viewTreeObserver.addOnPreDrawListener(this)
    }

    override fun onDetachedFromWindow() {
        viewTreeObserver.removeOnPreDrawListener(this)
        super.onDetachedFromWindow()
    }

    override fun onPreDraw(): Boolean {
        // Insets and the window origin can change while the mouse is stationary.
        if (isVisible) alignHotspot()
        return true
    }

    fun setPressedFeedback(isDown: Boolean) {
        pressed = isDown
        if (!isDown) {
            rippleAnimator?.cancel()
            rippleAnimator = ValueAnimator.ofFloat(0f, 1f).apply {
                duration = 260L
                interpolator = DecelerateInterpolator()
                addUpdateListener {
                    rippleProgress = it.animatedValue as Float
                    invalidate()
                }
                start()
            }
        } else {
            rippleProgress = 0f
            invalidate()
        }
    }

    override fun onDraw(canvas: Canvas) {
        if (pressed) {
            pressFillPaint.alpha = 55
            pressRingPaint.alpha = 180
            canvas.drawCircle(hotspotOffsetPx, hotspotOffsetPx, 7.5f * density, pressFillPaint)
            canvas.drawCircle(hotspotOffsetPx, hotspotOffsetPx, 7.5f * density, pressRingPaint)
        } else if (rippleProgress > 0f && rippleProgress < 1f) {
            val radius = (5f + 8f * rippleProgress) * density
            val alpha = ((1f - rippleProgress) * 190f).toInt().coerceIn(0, 255)
            pressRingPaint.alpha = alpha
            canvas.drawCircle(hotspotOffsetPx, hotspotOffsetPx, radius, pressRingPaint)
        }
        canvas.drawPath(arrowPath, strokePaint)
        canvas.drawPath(arrowPath, fillPaint)
    }
}
