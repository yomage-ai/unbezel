package com.yomage.unbezel

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.view.View

/**
 * Crisp Cobalt Blue (#284EF5) pointer cursor rendered inside the Accessibility overlay
 * whenever a Mac/Windows mouse crosses into this Android screen.
 */
class CursorOverlayView(context: Context) : View(context) {
    private val fillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#284EF5")
        style = Paint.Style.FILL
    }
    private val strokePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.WHITE
        style = Paint.Style.STROKE
        strokeWidth = 3.5f
        strokeJoin = Paint.Join.ROUND
    }
    private val arrowPath = Path()

    private var cursorX: Float = -100f
    private var cursorY: Float = -100f
    private var pointerVisible: Boolean = false

    fun updateCursor(x: Float, y: Float, visible: Boolean) {
        cursorX = x
        cursorY = y
        pointerVisible = visible
        invalidate()
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        if (!pointerVisible) return

        val s = resources.displayMetrics.density
        arrowPath.reset()
        arrowPath.moveTo(cursorX, cursorY)
        arrowPath.lineTo(cursorX, cursorY + 22f * s)
        arrowPath.lineTo(cursorX + 5.5f * s, cursorY + 17f * s)
        arrowPath.lineTo(cursorX + 9.5f * s, cursorY + 25f * s)
        arrowPath.lineTo(cursorX + 12.5f * s, cursorY + 23.5f * s)
        arrowPath.lineTo(cursorX + 8.5f * s, cursorY + 15.5f * s)
        arrowPath.lineTo(cursorX + 15.5f * s, cursorY + 15.5f * s)
        arrowPath.close()

        canvas.drawPath(arrowPath, strokePaint)
        canvas.drawPath(arrowPath, fillPaint)
    }
}
