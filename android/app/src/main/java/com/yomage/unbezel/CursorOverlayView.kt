package com.yomage.unbezel

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.view.View

/**
 * Crisp Cobalt Blue (#284EF5) pointer arrow sprite (32dp x 32dp) backed by a hardware layer.
 * Moved purely via GPU translationX/translationY inside its overlay FrameLayout so cursor
 * tracking runs at native 60/120Hz with zero full-screen redraws.
 */
class CursorOverlayView(context: Context) : View(context) {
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
    private val arrowPath = Path().apply {
        val s = density
        val pad = 2f * s
        moveTo(pad, pad)
        lineTo(pad, pad + 21f * s)
        lineTo(pad + 5.5f * s, pad + 16.5f * s)
        lineTo(pad + 9.2f * s, pad + 24f * s)
        lineTo(pad + 12.2f * s, pad + 22.5f * s)
        lineTo(pad + 8.5f * s, pad + 15f * s)
        lineTo(pad + 15f * s, pad + 15f * s)
        close()
    }

    val hotspotOffsetPx: Float = 2f * density
    val spriteSizePx: Int = (32f * density).toInt()

    init {
        setLayerType(LAYER_TYPE_HARDWARE, null)
        visibility = INVISIBLE
    }

    override fun onDraw(canvas: Canvas) {
        canvas.drawPath(arrowPath, strokePaint)
        canvas.drawPath(arrowPath, fillPaint)
    }
}
