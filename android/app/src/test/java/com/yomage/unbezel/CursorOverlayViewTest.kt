package com.yomage.unbezel

import android.app.Activity
import android.graphics.RectF
import android.os.Looper
import android.view.View
import android.view.WindowManager
import android.view.inspector.WindowInspector
import android.widget.FrameLayout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.time.Duration

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [34], qualifiers = "xxhdpi")
class CursorOverlayViewTest {
    private val activity = Robolectric.buildActivity(Activity::class.java).setup().get()
    private val overlay = FrameLayout(activity)
    private val cursor = CursorOverlayView(activity)

    init {
        activity.setContentView(overlay)
        overlay.addView(cursor, cursor.spriteSizePx, cursor.spriteSizePx)
        cursor.visibility = View.VISIBLE
    }

    private fun placeOverlay(left: Int, top: Int) {
        overlay.layout(left, top, left + 1200, top + 2608)
        overlay.viewTreeObserver.dispatchOnPreDraw()
    }

    private fun assertHotspot(x: Float, y: Float, pointer: CursorOverlayView = cursor) {
        val location = IntArray(2)
        pointer.getLocationOnScreen(location)
        assertEquals(x, location[0] + pointer.hotspotOffsetPx, 0.5f)
        assertEquals(y, location[1] + pointer.hotspotOffsetPx, 0.5f)
    }

    @Test
    fun statusBarInsetIsSubtractedFromTheSpritePosition() {
        placeOverlay(0, 96)
        cursor.moveToScreen(601f, 1245f)
        assertHotspot(601f, 1245f)
        cursor.moveToScreen(1199f, 2500f)
        assertHotspot(1199f, 2500f)
    }

    @Test
    fun relayoutKeepsAStationaryPointerOverTheSameScreenPixel() {
        cursor.moveToScreen(432f, 960f)
        for ((left, top) in listOf(0 to 0, 0 to 96, 84 to 0, 0 to 0)) {
            placeOverlay(left, top)
            assertHotspot(432f, 960f)
        }
    }

    @Test
    fun childLayoutAndFractionalCoordinatesDoNotAccumulateOffsets() {
        placeOverlay(64, 24)
        cursor.layout(900, 10, 900 + cursor.spriteSizePx, 10 + cursor.spriteSizePx)
        repeat(3) {
            cursor.moveToScreen(82.25f, 50.75f)
            assertHotspot(82.25f, 50.75f)
        }
    }

    private fun attachPointer(service: UnbezelAccessibilityService): FrameLayout {
        shadowOf(service).setCanDispatchGestures(true)
        service.movePointer(601f, 1245f, true)
        shadowOf(Looper.getMainLooper()).idleFor(Duration.ofMillis(50))
        return WindowInspector.getGlobalWindowViews().single {
            (it.layoutParams as? WindowManager.LayoutParams)?.type ==
                WindowManager.LayoutParams.TYPE_ACCESSIBILITY_OVERLAY
        } as FrameLayout
    }

    @Test
    @Config(sdk = [35])
    fun accessibilityTapLandsAtTheVisibleTipAfterTheWindowMoves() {
        val service = Robolectric.buildService(UnbezelAccessibilityService::class.java).create().get()
        val window = attachPointer(service)
        val pointer = window.getChildAt(0) as CursorOverlayView
        assertEquals(View.VISIBLE, pointer.visibility)
        assertEquals(0, (window.layoutParams as WindowManager.LayoutParams).fitInsetsTypes)
        window.translationY = 96f
        window.viewTreeObserver.dispatchOnPreDraw()
        service.handleMouseButton(601f, 1245f, 0, true)
        service.handleMouseButton(601f, 1245f, 0, false)
        shadowOf(Looper.getMainLooper()).idle()
        assertEquals(1, shadowOf(service).gesturesDispatched.size)
        val downDispatch = shadowOf(service).gesturesDispatched[0]
        val downStroke = downDispatch.description().getStroke(0)
        assertTrue(downStroke.willContinue())
        val downBounds = RectF()
        downStroke.path.computeBounds(downBounds, true)
        assertEquals(601f, downBounds.left, 0f)
        assertEquals(1245f, downBounds.top, 0f)
        assertHotspot(downBounds.left, downBounds.top, pointer)
        downDispatch.callback()?.onCompleted(downDispatch.description())
        shadowOf(Looper.getMainLooper()).idle()
        assertEquals(2, shadowOf(service).gesturesDispatched.size)
        val upStroke = shadowOf(service).gesturesDispatched[1].description().getStroke(0)
        assertFalse(upStroke.willContinue())
        val upBounds = RectF()
        upStroke.path.computeBounds(upBounds, true)
        assertEquals(601f, upBounds.left, 0f)
        assertEquals(1245f, upBounds.top, 0f)
        assertHotspot(upBounds.left, upBounds.top, pointer)
    }

    @Test
    fun fastMovesAndDragKeepBothEndsInScreenCoordinates() {
        val service = Robolectric.buildService(UnbezelAccessibilityService::class.java).create().get()
        val window = attachPointer(service)
        val pointer = window.getChildAt(0) as CursorOverlayView
        val main = shadowOf(Looper.getMainLooper())
        window.translationX = 84f
        service.movePointer(100f, 200f, true)
        service.movePointer(250f, 310f, true)
        main.idleFor(Duration.ofMillis(50))
        assertHotspot(250f, 310f, pointer)
        service.handleMouseButton(250f, 310f, 0, true)
        main.idle()
        assertEquals(1, shadowOf(service).gesturesDispatched.size)
        val downDispatch = shadowOf(service).gesturesDispatched[0]
        assertTrue(downDispatch.description().getStroke(0).willContinue())
        val startBounds = RectF()
        downDispatch.description().getStroke(0).path.computeBounds(startBounds, true)
        assertEquals(RectF(250f, 310f, 250f, 310f), startBounds)
        downDispatch.callback()?.onCompleted(downDispatch.description())
        service.movePointer(850f, 900f, true)
        main.idleFor(Duration.ofMillis(50))
        assertEquals(2, shadowOf(service).gesturesDispatched.size)
        val moveDispatch = shadowOf(service).gesturesDispatched[1]
        assertTrue(moveDispatch.description().getStroke(0).willContinue())
        val bounds = RectF()
        moveDispatch.description().getStroke(0).path.computeBounds(bounds, true)
        assertEquals(RectF(250f, 310f, 850f, 900f), bounds)
        assertHotspot(bounds.right, bounds.bottom, pointer)
        moveDispatch.callback()?.onCompleted(moveDispatch.description())
        service.handleMouseButton(850f, 900f, 0, false)
        main.idleFor(Duration.ofMillis(50))
        assertEquals(3, shadowOf(service).gesturesDispatched.size)
        val liftDispatch = shadowOf(service).gesturesDispatched[2]
        assertFalse(liftDispatch.description().getStroke(0).willContinue())
        liftDispatch.callback()?.onCompleted(liftDispatch.description())
        service.hideCursor()
        main.idleFor(Duration.ofMillis(50))
        assertEquals(View.INVISIBLE, pointer.visibility)
    }
}
