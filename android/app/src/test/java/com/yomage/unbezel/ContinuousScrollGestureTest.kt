package com.yomage.unbezel

import android.graphics.Path
import android.graphics.RectF
import android.os.Looper
import android.view.ViewConfiguration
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
@Config(manifest = Config.NONE, sdk = [34], qualifiers = "w360dp-h800dp-xxhdpi")
class ContinuousScrollGestureTest {

    private fun createService(): UnbezelAccessibilityService {
        val service = Robolectric.buildService(UnbezelAccessibilityService::class.java).create().get()
        shadowOf(service).setCanDispatchGestures(true)
        return service
    }

    private fun completeLatestGesture(service: UnbezelAccessibilityService) {
        val latest = shadowOf(service).gesturesDispatched.last()
        latest.callback()?.onCompleted(latest.description())
        shadowOf(Looper.getMainLooper()).idle()
    }

    private fun cancelLatestGesture(service: UnbezelAccessibilityService) {
        val latest = shadowOf(service).gesturesDispatched.last()
        latest.callback()?.onCancelled(latest.description())
        shadowOf(Looper.getMainLooper()).idle()
    }

    private fun pathBounds(path: Path): RectF {
        val bounds = RectF()
        path.computeBounds(bounds, true)
        return bounds
    }

    @Test
    fun continuousTrackpadScrollSerializesInFlightEventsAndChainsWithoutCancelling() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Start scrolling (1.0 unit = 144px on xxhdpi, exceeds touchSlop immediately).
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()

        assertEquals("first scroll must dispatch immediately", 1, shadow.gesturesDispatched.size)
        val firstStroke = shadow.gesturesDispatched[0].description().getStroke(0)
        assertTrue("first scroll stroke must keep finger down (willContinue=true)", firstStroke.willContinue())
        assertTrue(
            "segment duration must stay short (16..32ms), got ${firstStroke.duration}",
            firstStroke.duration in 16L..32L
        )
        val firstBounds = pathBounds(firstStroke.path)
        assertEquals(540f, firstBounds.left, 0.5f)
        assertEquals(540f, firstBounds.right, 0.5f)
        assertEquals(1200f, firstBounds.bottom, 0.5f)
        assertEquals(1056f, firstBounds.top, 0.5f)

        // While the first gesture is STILL in flight, bombard with 10 rapid trackpad events:
        // must NOT dispatch overlapping gestures (which would ACTION_CANCEL the in-flight stroke!).
        repeat(10) {
            service.handleScroll(540f, 1200f, 0f, -0.2f)
            main.idleFor(Duration.ofMillis(4))
        }
        assertEquals(
            "rapid trackpad events during in-flight gesture must coalesce instead of cancelling it",
            1,
            shadow.gesturesDispatched.size
        )

        // Once the first segment completes, accumulated deltas (10 * -0.2 * 144 = -288px) chain seamlessly from firstBounds.top.
        completeLatestGesture(service)
        assertEquals(2, shadow.gesturesDispatched.size)
        val secondStroke = shadow.gesturesDispatched[1].description().getStroke(0)
        assertTrue("chained segment should keep finger down", secondStroke.willContinue())
        val secondBounds = pathBounds(secondStroke.path)
        assertEquals(firstBounds.left, secondBounds.left, 0.5f)
        assertEquals(firstBounds.top, secondBounds.bottom, 0.5f)
        assertEquals(firstBounds.top - 288f, secondBounds.top, 0.5f)

        // Complete the second segment with no further input: stays held at 120ms for sequential wheel notches,
        // then lifts cleanly after 150ms idle timeout.
        completeLatestGesture(service)
        main.idleFor(Duration.ofMillis(120))
        assertEquals("should keep finger down across 120ms mouse-wheel cadence", 2, shadow.gesturesDispatched.size)

        main.idleFor(Duration.ofMillis(50))
        assertEquals("idle timeout must dispatch clean lift stroke", 3, shadow.gesturesDispatched.size)
        val liftStroke = shadow.gesturesDispatched[2].description().getStroke(0)
        assertFalse("lift stroke must release finger (willContinue=false)", liftStroke.willContinue())
        val liftBounds = pathBounds(liftStroke.path)
        assertEquals(secondBounds.left, liftBounds.left, 0.5f)
        assertEquals(secondBounds.top, liftBounds.top, 0.5f)
        assertEquals(secondBounds.top, liftBounds.bottom, 0.5f)
        completeLatestGesture(service)
    }

    @Test
    fun sequentialMouseWheelNotchesShareOneContinuousDragWithoutRePayingTouchSlop() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Notch 1 (dy = -1.0 -> -144px on xxhdpi).
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        assertEquals(1, shadow.gesturesDispatched.size)
        val notch1Bounds = pathBounds(shadow.gesturesDispatched[0].description().getStroke(0).path)
        assertEquals(144f, notch1Bounds.height(), 0.5f)
        completeLatestGesture(service)

        // Notch 2 arrives 110ms later (typical mouse-wheel turn speed): must continue same finger without lifting!
        main.idleFor(Duration.ofMillis(110))
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        assertEquals(2, shadow.gesturesDispatched.size)
        val notch2Stroke = shadow.gesturesDispatched[1].description().getStroke(0)
        assertTrue("second wheel notch should continue without lifting", notch2Stroke.willContinue())
        val notch2Bounds = pathBounds(notch2Stroke.path)
        assertEquals(notch1Bounds.top, notch2Bounds.bottom, 0.5f)
        assertEquals(notch1Bounds.top - 144f, notch2Bounds.top, 0.5f)
    }

    @Test
    fun tinySubTouchSlopBrushAndDiagonalSubSlopMotionDoNotTouchDown() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)
        val touchSlop = ViewConfiguration.get(service).scaledTouchSlop
        assertTrue("sanity check touchSlop=$touchSlop", touchSlop >= 16)

        // 0.1 units = 14.4px on xxhdpi, strictly below touchSlop (48px).
        service.handleScroll(540f, 1200f, 0f, -0.1f)
        main.idleFor(Duration.ofMillis(300))

        assertTrue(
            "sub-touchSlop brush must not inject a short touch that Android could interpret as a tap",
            shadow.gesturesDispatched.isEmpty()
        )

        // Diagonal motion where Euclidean distance (61.1px) exceeds touchSlop+4 (52px),
        // but EACH individual axis (0.3 * 144 = 43.2px) stays below touchSlop (48px):
        // must NOT touch down, otherwise a single-axis ScrollView's clickable child receives a click.
        service.handleScroll(540f, 1200f, 0.3f, -0.3f)
        main.idleFor(Duration.ofMillis(300))
        assertTrue(
            "diagonal sub-slop motion must not start a touch gesture",
            shadow.gesturesDispatched.isEmpty()
        )

        // Multiple gentle trackpad frames (2 * 0.25 * 144 = 72px >= 52px on Y) accumulate past touchSlop.
        repeat(2) {
            service.handleScroll(540f, 1200f, 0f, -0.25f)
            main.idleFor(Duration.ofMillis(10))
        }
        assertEquals(1, shadow.gesturesDispatched.size)
        val firstStroke = shadow.gesturesDispatched[0].description().getStroke(0)
        assertTrue(firstStroke.willContinue())
        val firstBounds = pathBounds(firstStroke.path)
        completeLatestGesture(service)

        // Once the finger is already down, even a tiny 0.05-unit (7.2px) micro-scroll moves immediately!
        service.handleScroll(540f, 1200f, 0f, -0.05f)
        main.idle()
        assertEquals(
            "once finger is down, sub-touchSlop micro-scroll should continue immediately",
            2,
            shadow.gesturesDispatched.size
        )
        val secondBounds = pathBounds(shadow.gesturesDispatched[1].description().getStroke(0).path)
        assertEquals(firstBounds.top, secondBounds.bottom, 0.5f)
        assertEquals(firstBounds.top - 7.2f, secondBounds.top, 0.5f)
    }

    @Test
    fun longScrollReanchorsCleanlyAtScreenBoundary() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Scroll far upward from near the upper third so we exhaust top runway and must re-anchor.
        repeat(10) {
            service.handleScroll(540f, 600f, 0f, -1.5f)
            main.idle()
            while (shadow.gesturesDispatched.isNotEmpty()) {
                val before = shadow.gesturesDispatched.size
                completeLatestGesture(service)
                if (shadow.gesturesDispatched.size == before) break
            }
        }
        main.idleFor(Duration.ofMillis(180))
        completeLatestGesture(service)

        val gestures = shadow.gesturesDispatched
        assertTrue("long scroll should emit multiple strokes, got ${gestures.size}", gestures.size >= 5)

        val lifts = gestures.count { !it.description().getStroke(0).willContinue() }
        assertTrue(
            "long scroll hitting top boundary must lift to re-anchor and lift again at end (lifts=$lifts)",
            lifts >= 2
        )

        val dm = service.resources.displayMetrics
        for (g in gestures) {
            val bounds = pathBounds(g.description().getStroke(0).path)
            assertTrue("stroke left must stay inside screen (>=0), got ${bounds.left}", bounds.left >= 0f)
            assertTrue("stroke top must stay below status bar inset (>=120), got ${bounds.top}", bounds.top >= 120f)
            assertTrue(
                "stroke bottom must stay above nav bar inset, got ${bounds.bottom} / ${dm.heightPixels}",
                bounds.bottom <= dm.heightPixels - 140f + 0.5f
            )
        }
    }

    @Test
    fun liveLeftButtonDragMovesImmediatelyBeforeRelease() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Press left button on a webpage -> finger touches down IMMEDIATELY (before mouse-up!).
        service.handleMouseButton(540f, 1500f, 0, true)
        main.idle()
        assertEquals("mouse-down must immediately inject touch-down", 1, shadow.gesturesDispatched.size)
        val downStroke = shadow.gesturesDispatched[0].description().getStroke(0)
        assertTrue("touch-down must keep finger pressed (willContinue=true)", downStroke.willContinue())
        val downBounds = pathBounds(downStroke.path)
        assertEquals(RectF(540f, 1500f, 540f, 1500f), downBounds)
        completeLatestGesture(service)

        // Move cursor while button stays pressed -> webpage scrolls LIVE before mouse-up!
        service.movePointer(540f, 1320f, true)
        main.idle()
        assertEquals("drag move must dispatch live while button is still held", 2, shadow.gesturesDispatched.size)
        val drag1 = shadow.gesturesDispatched[1].description().getStroke(0)
        assertTrue(drag1.willContinue())
        assertEquals(RectF(540f, 1320f, 540f, 1500f), pathBounds(drag1.path))

        // Rapid cursor updates while drag1 is in flight coalesce cleanly without cancelling drag1.
        service.movePointer(540f, 1200f, true)
        service.movePointer(540f, 1080f, true)
        main.idle()
        assertEquals("must not overlap in-flight drag segment", 2, shadow.gesturesDispatched.size)

        completeLatestGesture(service)
        assertEquals(3, shadow.gesturesDispatched.size)
        val drag2 = shadow.gesturesDispatched[2].description().getStroke(0)
        assertTrue(drag2.willContinue())
        assertEquals(RectF(540f, 1080f, 540f, 1320f), pathBounds(drag2.path))
        completeLatestGesture(service)

        // Release mouse button -> lifts cleanly at final cursor coordinate.
        service.handleMouseButton(540f, 1060f, 0, false)
        main.idle()
        assertEquals(4, shadow.gesturesDispatched.size)
        val lift = shadow.gesturesDispatched[3].description().getStroke(0)
        assertFalse("mouse-up must release finger (willContinue=false)", lift.willContinue())
        assertEquals(RectF(540f, 1060f, 540f, 1080f), pathBounds(lift.path))
    }

    @Test
    fun bottomEdgeSwipeUpAndHoldOneSecondForRecentsKeepsFingerDownAndEmitsSettlePulses() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // 1. Press right at the physical bottom gesture bar edge (y=2395 on 1080x2400).
        service.handleMouseButton(540f, 2395f, 0, true)
        main.idle()
        assertEquals(1, shadow.gesturesDispatched.size)
        val downStroke = shadow.gesturesDispatched[0].description().getStroke(0)
        assertTrue(downStroke.willContinue())
        val downBounds = pathBounds(downStroke.path)
        assertEquals("bottom-edge touch must NOT be clamped away from gesture bar", 2395f, downBounds.top, 0.5f)
        completeLatestGesture(service)

        // 2. Drag upward to screen center while keeping button held.
        service.movePointer(540f, 1800f, true)
        main.idle()
        completeLatestGesture(service)
        service.movePointer(540f, 1200f, true)
        main.idle()
        assertEquals(3, shadow.gesturesDispatched.size)
        assertEquals(RectF(540f, 1200f, 540f, 1800f), pathBounds(shadow.gesturesDispatched[2].description().getStroke(0).path))
        completeLatestGesture(service)

        // 3. Hold stationary at screen center for > 1 second (Recents pause gesture):
        // 4 bounded alternating +/-1px settle pulses fire with willContinue=true (non-zero displacement
        // so AOSP MotionEventInjector emits real ACTION_MOVE events instead of cancelling), ending back
        // at exact X=540 with zero net drift while keeping the finger held down for 1+ second.
        repeat(4) {
            main.idleFor(Duration.ofMillis(200))
            completeLatestGesture(service)
        }
        val countAfterPulses = shadow.gesturesDispatched.size
        assertEquals("expected 4 bounded alternating hold-settle pulses", 7, countAfterPulses)
        for (i in 3 until countAfterPulses) {
            val pulse = shadow.gesturesDispatched[i].description().getStroke(0)
            assertTrue("hold-settle pulse $i must keep finger down", pulse.willContinue())
            val pulseBounds = pathBounds(pulse.path)
            assertTrue(
                "hold-settle pulse $i must have non-zero displacement (>=1px) for AOSP MotionEventInjector",
                pulseBounds.width() >= 1f
            )
            assertTrue(
                "hold-settle pulse $i must stay within 1px of hold point",
                pulseBounds.width() <= 1.5f && pulseBounds.height() == 0f
            )
            assertEquals(RectF(540f, 1200f, 541f, 1200f), pulseBounds)
        }

        // Wait another full second while still holding: NO extra pulses and NO premature lift!
        main.idleFor(Duration.ofMillis(1_000))
        assertEquals("hold should stay quiet after bounded settle pulses", countAfterPulses, shadow.gesturesDispatched.size)

        // 4. Finally release left mouse button -> lifts cleanly at exact original center (540, 1200) with zero drift!
        service.handleMouseButton(540f, 1200f, 0, false)
        main.idle()
        assertEquals(countAfterPulses + 1, shadow.gesturesDispatched.size)
        val finalLift = shadow.gesturesDispatched.last().description().getStroke(0)
        assertFalse("release must lift finger", finalLift.willContinue())
        assertEquals(RectF(540f, 1200f, 540f, 1200f), pathBounds(finalLift.path))
    }

    @Test
    fun cursorCoalescingNeverCrossesButtonUpOrDownBoundariesWithoutIdle() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Sequence A: Active touch at (540, 1500) -> queue move(A) -> Up(A) -> move(B) WITHOUT idle().
        // Post-release move(B) must NOT bleed ahead of Up(A) to cause an unintended drag to B.
        service.handleMouseButton(540f, 1500f, 0, true)
        main.idle()
        completeLatestGesture(service)

        service.movePointer(540f, 1300f, true)
        service.handleMouseButton(540f, 1300f, 0, false)
        service.movePointer(180f, 400f, true)
        main.idle()

        assertEquals(2, shadow.gesturesDispatched.size)
        val releaseStroke = shadow.gesturesDispatched[1].description().getStroke(0)
        assertFalse("release stroke must lift at A=(540,1300)", releaseStroke.willContinue())
        assertEquals(RectF(540f, 1300f, 540f, 1500f), pathBounds(releaseStroke.path))
        completeLatestGesture(service)

        // Sequence B: Idle cursor -> queue move(A) -> Down(B) -> move(C) WITHOUT idle().
        // Pre-press move(A) must not swallow post-press move(C); live drag must reach C.
        service.movePointer(100f, 200f, true)
        service.handleMouseButton(540f, 2395f, 0, true)
        service.movePointer(540f, 1200f, true)
        main.idle()

        assertEquals(3, shadow.gesturesDispatched.size)
        val downB = shadow.gesturesDispatched[2].description().getStroke(0)
        assertTrue(downB.willContinue())
        assertEquals(RectF(540f, 2395f, 540f, 2395f), pathBounds(downB.path))

        completeLatestGesture(service)
        assertEquals(4, shadow.gesturesDispatched.size)
        val dragToC = shadow.gesturesDispatched[3].description().getStroke(0)
        assertTrue(dragToC.willContinue())
        assertEquals(RectF(540f, 1200f, 540f, 2395f), pathBounds(dragToC.path))
    }

    @Test
    fun focusLossPreservesAlreadyRequestedQuickSwipeReleaseEndpoint() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Down(A) in flight -> Up(B) requests release to B -> hideCursor() arrives before Down(A) completes.
        service.handleMouseButton(540f, 1800f, 0, true)
        service.handleMouseButton(540f, 1100f, 0, false)
        service.hideCursor()
        main.idle()

        assertEquals(1, shadow.gesturesDispatched.size)
        completeLatestGesture(service)

        assertEquals(2, shadow.gesturesDispatched.size)
        val swipeRelease = shadow.gesturesDispatched[1].description().getStroke(0)
        assertFalse("release stroke must lift cleanly", swipeRelease.willContinue())
        assertEquals(
            "focus loss must not overwrite already-requested release endpoint B=(540,1100)",
            RectF(540f, 1100f, 540f, 1800f),
            pathBounds(swipeRelease.path)
        )
    }

    @Test
    fun cancelledPriorTouchLiftPreservesQueuedPressAndLiveDrag() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Start click 1: Down1 -> complete -> Up1 lift is now in flight.
        service.handleMouseButton(300f, 700f, 0, true)
        service.handleMouseButton(300f, 700f, 0, false)
        main.idle()
        completeLatestGesture(service) // Down1 finishes -> Up1 lift dispatched and in flight
        assertEquals(2, shadow.gesturesDispatched.size)
        assertFalse(shadow.gesturesDispatched[1].description().getStroke(0).willContinue())

        // While Up1 lift is in flight, user presses Down2 at bottom edge and starts moving up.
        service.handleMouseButton(540f, 2395f, 0, true)
        service.movePointer(540f, 1800f, true)
        main.idle()
        assertEquals(2, shadow.gesturesDispatched.size)

        // OS cancels the earlier Up1 lift -> Down2 must STILL start and retain live drag tracking!
        cancelLatestGesture(service)
        assertEquals("queued Down2 must start after cancelled prior lift", 3, shadow.gesturesDispatched.size)
        val down2 = shadow.gesturesDispatched[2].description().getStroke(0)
        assertTrue(down2.willContinue())
        assertEquals(RectF(540f, 2395f, 540f, 2395f), pathBounds(down2.path))

        // Completing Down2 immediately drags to the pre-start target (540, 1800).
        completeLatestGesture(service)
        assertEquals(4, shadow.gesturesDispatched.size)
        val drag1 = shadow.gesturesDispatched[3].description().getStroke(0)
        assertTrue(drag1.willContinue())
        assertEquals(RectF(540f, 1800f, 540f, 2395f), pathBounds(drag1.path))
        completeLatestGesture(service)

        // Subsequent live mouse movement MUST still work (physicalLeftDown was preserved!).
        service.movePointer(540f, 1200f, true)
        main.idle()
        assertEquals("live dragging must remain active after prior lift cancellation", 5, shadow.gesturesDispatched.size)
        val drag2 = shadow.gesturesDispatched[4].description().getStroke(0)
        assertTrue(drag2.willContinue())
        assertEquals(RectF(540f, 1200f, 540f, 1800f), pathBounds(drag2.path))
    }

    @Test
    fun queuedPressBehindActiveReleaseOrClickPairPreservesPreStartDragTarget() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Touch 1 is in flight with release requested; queue click 2 pair + held Down3 behind it.
        service.handleMouseButton(300f, 700f, 0, true)
        service.handleMouseButton(300f, 700f, 0, false)
        service.handleMouseButton(320f, 720f, 0, true)
        service.handleMouseButton(320f, 720f, 0, false)
        service.handleMouseButton(540f, 2395f, 0, true)
        service.movePointer(540f, 1200f, true)
        main.idle()

        // Drain Down1 -> Up1 -> Click2 -> Down3.
        assertEquals(1, shadow.gesturesDispatched.size)
        completeLatestGesture(service) // Down1 -> Up1
        assertEquals(2, shadow.gesturesDispatched.size)
        completeLatestGesture(service) // Up1 -> Click2 fast-path tap at (320, 720)
        assertEquals(3, shadow.gesturesDispatched.size)
        assertEquals(RectF(320f, 720f, 320f, 720f), pathBounds(shadow.gesturesDispatched[2].description().getStroke(0).path))
        completeLatestGesture(service) // Click2 -> Down3 touch-down at (540, 2395)
        assertEquals(4, shadow.gesturesDispatched.size)
        assertEquals(RectF(540f, 2395f, 540f, 2395f), pathBounds(shadow.gesturesDispatched[3].description().getStroke(0).path))

        // Completing Down3 must immediately drag to (540, 1200) without waiting for another move or mouse-up!
        completeLatestGesture(service)
        assertEquals(5, shadow.gesturesDispatched.size)
        val drag = shadow.gesturesDispatched[4].description().getStroke(0)
        assertTrue(drag.willContinue())
        assertEquals(RectF(540f, 1200f, 540f, 2395f), pathBounds(drag.path))
    }

    @Test
    fun stationaryLongPressHoldsWithoutPrematureLiftOrTimeout() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        service.handleMouseButton(400f, 900f, 0, true)
        main.idle()
        assertEquals(1, shadow.gesturesDispatched.size)
        completeLatestGesture(service)

        // Hold completely still for 800ms: finger remains pressed with zero spurious moves or lifts.
        main.idleFor(Duration.ofMillis(800))
        assertEquals(1, shadow.gesturesDispatched.size)

        service.handleMouseButton(400f, 900f, 0, false)
        main.idle()
        assertEquals(2, shadow.gesturesDispatched.size)
        assertFalse(shadow.gesturesDispatched[1].description().getStroke(0).willContinue())
    }

    @Test
    fun rapidDoubleClickProducesTwoCompleteClickCycles() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        service.handleMouseButton(300f, 700f, 0, true)
        service.handleMouseButton(300f, 700f, 0, false)
        service.handleMouseButton(300f, 700f, 0, true)
        service.handleMouseButton(300f, 700f, 0, false)
        main.idle()

        // First click's Down is in flight; complete Down1 -> Up1 -> fast-path Click2.
        assertEquals(1, shadow.gesturesDispatched.size)
        assertTrue(shadow.gesturesDispatched[0].description().getStroke(0).willContinue())

        completeLatestGesture(service) // Down1 completes -> Up1 dispatches
        assertEquals(2, shadow.gesturesDispatched.size)
        assertFalse(shadow.gesturesDispatched[1].description().getStroke(0).willContinue())

        completeLatestGesture(service) // Up1 completes -> paired [Down2, Up2] dispatches as single tap
        assertEquals(3, shadow.gesturesDispatched.size)
        assertFalse(shadow.gesturesDispatched[2].description().getStroke(0).willContinue())
        assertEquals(RectF(300f, 700f, 300f, 700f), pathBounds(shadow.gesturesDispatched[2].description().getStroke(0).path))
    }

    @Test
    fun focusLossWhileHoldingLeftButtonLiftsActiveTouchCleanly() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        service.handleMouseButton(540f, 1500f, 0, true)
        main.idle()
        completeLatestGesture(service)
        service.movePointer(540f, 1100f, true)
        main.idle()
        completeLatestGesture(service)
        assertEquals(2, shadow.gesturesDispatched.size)
        assertTrue(shadow.gesturesDispatched[1].description().getStroke(0).willContinue())

        // Focus leaves Android while left button is still held -> must immediately lift finger at (540, 1100).
        service.hideCursor()
        main.idle()
        assertEquals(3, shadow.gesturesDispatched.size)
        val lift = shadow.gesturesDispatched[2].description().getStroke(0)
        assertFalse("focus loss must lift held touch finger", lift.willContinue())
        assertEquals(RectF(540f, 1100f, 540f, 1100f), pathBounds(lift.path))
    }

    @Test
    fun quickClickWhileScrollInFlightWaitsForLiftAndScrollDoesNotCancelTap() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Start scroll S1 and leave it in flight.
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        assertEquals(1, shadow.gesturesDispatched.size)

        // Queue BOTH mouse-down and mouse-up BEFORE S1's callback fires: must NOT cancel S1!
        service.handleMouseButton(320f, 740f, 0, true)
        service.handleMouseButton(320f, 740f, 0, false)
        main.idle()
        assertEquals("quick click must wait for in-flight scroll instead of cancelling it", 1, shadow.gesturesDispatched.size)

        // S1 completes -> dispatches clean scroll lift first.
        completeLatestGesture(service)
        assertEquals("must lift active scroll before tapping", 2, shadow.gesturesDispatched.size)
        assertFalse(shadow.gesturesDispatched[1].description().getStroke(0).willContinue())

        // Lift completes -> now dispatches the queued paired Tap cleanly.
        completeLatestGesture(service)
        assertEquals("tap must dispatch right after lift completes", 3, shadow.gesturesDispatched.size)
        val tapStroke = shadow.gesturesDispatched[2].description().getStroke(0)
        assertFalse(tapStroke.willContinue())
        val tapBounds = pathBounds(tapStroke.path)
        assertEquals(320f, tapBounds.left, 0.5f)
        assertEquals(740f, tapBounds.top, 0.5f)

        // Incoming trackpad momentum while the Tap is STILL in flight must NOT interrupt the Tap!
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        assertEquals("incoming scroll must wait until in-flight tap completes", 3, shadow.gesturesDispatched.size)

        // Once the Tap finishes, the waiting scroll starts a fresh session cleanly.
        completeLatestGesture(service)
        assertEquals(4, shadow.gesturesDispatched.size)
        assertTrue(shadow.gesturesDispatched[3].description().getStroke(0).willContinue())
    }

    @Test
    fun focusLossAndNavigationKeepTerminationPendingAcrossNewScrollInput() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // 1. Focus loss (hideCursor) during an in-flight stroke followed immediately (NO main.idle())
        // by rapid re-entry at the SAME coordinates: must lift S1 first AND keep the new scroll!
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        assertEquals(1, shadow.gesturesDispatched.size)

        service.hideCursor()
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        assertEquals(1, shadow.gesturesDispatched.size)

        // Completing S1 MUST still lift S1 instead of continuing it across the focus boundary.
        completeLatestGesture(service)
        assertEquals(2, shadow.gesturesDispatched.size)
        val liftStroke = shadow.gesturesDispatched[1].description().getStroke(0)
        assertFalse("pending focus-loss lift must not be revoked by new scroll", liftStroke.willContinue())
        val liftBounds = pathBounds(liftStroke.path)
        assertEquals(1056f, liftBounds.top, 0.5f)
        assertEquals(1056f, liftBounds.bottom, 0.5f)

        // After the lift finishes, the post-reentry scroll starts a fresh session at (540, 1200).
        completeLatestGesture(service)
        assertEquals(3, shadow.gesturesDispatched.size)
        val newSession = shadow.gesturesDispatched[2].description().getStroke(0)
        assertTrue(newSession.willContinue())
        val newBounds = pathBounds(newSession.path)
        assertEquals(1200f, newBounds.bottom, 0.5f)
        assertEquals(1056f, newBounds.top, 0.5f)

        // 2. Navigation key (Escape -> Back) while a stroke is in flight followed immediately (NO main.idle())
        // by a subsequent scroll: old stroke must still lift first before the new session starts.
        service.handleKey("Escape", true)
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        completeLatestGesture(service)
        assertEquals(4, shadow.gesturesDispatched.size)
        assertFalse(
            "Escape navigation lift must complete before any subsequent scroll starts",
            shadow.gesturesDispatched[3].description().getStroke(0).willContinue()
        )
        completeLatestGesture(service)
        assertEquals(5, shadow.gesturesDispatched.size)
        assertTrue(shadow.gesturesDispatched[4].description().getStroke(0).willContinue())
    }

    @Test
    fun focusLossAndNavigationDropQueuedPointerGesturesAfterScrollLift() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Start scroll S1, queue a click while S1 is in flight, then lose focus before S1 completes.
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        assertEquals(1, shadow.gesturesDispatched.size)

        service.handleMouseButton(320f, 740f, 0, true)
        service.handleMouseButton(320f, 740f, 0, false)
        service.hideCursor()
        main.idle()
        assertEquals(1, shadow.gesturesDispatched.size)

        // Complete S1 -> lifts S1 cleanly; complete lift -> queued click must NOT execute after focus loss!
        completeLatestGesture(service)
        assertEquals(2, shadow.gesturesDispatched.size)
        assertFalse(shadow.gesturesDispatched[1].description().getStroke(0).willContinue())
        completeLatestGesture(service)
        assertEquals("queued tap must be dropped on focus loss", 2, shadow.gesturesDispatched.size)

        // Same guarantee when Escape navigation arrives after a queued drag while a scroll is in flight.
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        assertEquals(3, shadow.gesturesDispatched.size)
        service.handleMouseButton(300f, 700f, 0, true)
        service.handleMouseButton(300f, 900f, 0, false)
        service.handleKey("Escape", true)
        main.idle()
        completeLatestGesture(service)
        assertEquals(4, shadow.gesturesDispatched.size)
        assertFalse(shadow.gesturesDispatched[3].description().getStroke(0).willContinue())
        completeLatestGesture(service)
        assertEquals("queued drag must be dropped on navigation key", 4, shadow.gesturesDispatched.size)
    }

    @Test
    fun quickClickFollowedImmediatelyByScrollPreservesBothWithoutIdle() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        assertEquals(1, shadow.gesturesDispatched.size)

        // Queue click AND subsequent scroll back-to-back without main.idle().
        service.handleMouseButton(320f, 740f, 0, true)
        service.handleMouseButton(320f, 740f, 0, false)
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()

        // Must execute in strict order: S1 completes -> lift -> tap -> new scroll!
        completeLatestGesture(service)
        assertEquals(2, shadow.gesturesDispatched.size)
        assertFalse(shadow.gesturesDispatched[1].description().getStroke(0).willContinue())

        completeLatestGesture(service)
        assertEquals(3, shadow.gesturesDispatched.size)
        val tapBounds = pathBounds(shadow.gesturesDispatched[2].description().getStroke(0).path)
        assertEquals(320f, tapBounds.left, 0.5f)
        assertEquals(740f, tapBounds.top, 0.5f)

        completeLatestGesture(service)
        assertEquals("scroll queued immediately after click must not be lost", 4, shadow.gesturesDispatched.size)
        assertTrue(shadow.gesturesDispatched[3].description().getStroke(0).willContinue())
    }

    @Test
    fun cancelledTapResumesPendingScrollAndExpiresSubThresholdResidue() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Case 1: Touch in flight + full pending scroll -> touch cancelled -> scroll starts immediately.
        service.handleMouseButton(320f, 740f, 0, true)
        service.handleMouseButton(320f, 740f, 0, false)
        main.idle()
        assertEquals(1, shadow.gesturesDispatched.size)

        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        assertEquals(1, shadow.gesturesDispatched.size)

        cancelLatestGesture(service)
        assertEquals("cancelling touch must immediately resume waiting scroll", 2, shadow.gesturesDispatched.size)
        assertTrue(shadow.gesturesDispatched[1].description().getStroke(0).willContinue())
        completeLatestGesture(service)
        main.idleFor(Duration.ofMillis(180))
        completeLatestGesture(service)

        // Case 2: Touch in flight + sub-threshold scroll -> touch cancelled -> residue expires after 250ms
        // instead of lingering and replaying with unrelated later input.
        val before = shadow.gesturesDispatched.size
        service.handleMouseButton(320f, 740f, 0, true)
        service.handleMouseButton(320f, 740f, 0, false)
        main.idle()
        service.handleScroll(540f, 1200f, 0f, -0.25f) // -36px < 52px threshold
        main.idle()
        cancelLatestGesture(service)
        assertEquals(before + 1, shadow.gesturesDispatched.size)

        // Wait past 250ms expiration, then send another -0.25f (-36px < 52px): must NOT combine with stale -36px.
        main.idleFor(Duration.ofMillis(300))
        service.handleScroll(540f, 1200f, 0f, -0.25f)
        main.idle()
        assertEquals("expired sub-threshold residue after cancelled touch must not linger", before + 1, shadow.gesturesDispatched.size)
    }

    @Test
    fun smallDiagonalContinuationAwayFromEdgesDoesNotTriggerBoundaryLift() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Start active vertical scroll away from screen edges.
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        completeLatestGesture(service)
        val firstBounds = pathBounds(shadow.gesturesDispatched[0].description().getStroke(0).path)

        // Send a tiny diagonal delta (~1.5px, ~1.5px; hypot=2.12px >= 2px, each axis < 2px):
        // since neither axis is clipped by screen bounds, it must continue smoothly WITHOUT lifting!
        service.handleScroll(540f, 1200f, 0.0105f, -0.0105f)
        main.idle()

        assertEquals(2, shadow.gesturesDispatched.size)
        val contStroke = shadow.gesturesDispatched[1].description().getStroke(0)
        assertTrue("small unclipped diagonal continuation must keep finger down", contStroke.willContinue())
        val contBounds = pathBounds(contStroke.path)
        assertEquals(firstBounds.top, contBounds.bottom, 0.5f)
        assertEquals(firstBounds.top - 1.512f, contBounds.top, 0.25f)
    }

    @Test
    fun cursorJumpDiscardsPreviousPanePendingDeltasInMailboxAndMainQueue() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Part A: Two scroll events over different panes arrive in the mailbox BEFORE the main thread drains.
        service.handleScroll(540f, 1200f, 0f, -2.0f)
        service.handleScroll(540f, 400f, 0f, -1.0f)
        main.idle()

        assertEquals(1, shadow.gesturesDispatched.size)
        val paneBBounds = pathBounds(shadow.gesturesDispatched[0].description().getStroke(0).path)
        assertEquals(400f, paneBBounds.bottom, 0.5f)
        assertEquals("pane B must receive only its own -144px delta, not pane A's -288px", 256f, paneBBounds.top, 0.5f)
        completeLatestGesture(service)
        main.idleFor(Duration.ofMillis(180))
        completeLatestGesture(service)

        // Part B: Active stroke on pane A has a large pending backlog, then cursor jumps to pane B.
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        val afterStart = shadow.gesturesDispatched.size
        // Accumulate backlog on pane A while S1 is in flight.
        service.handleScroll(540f, 1200f, 0f, -2.0f)
        main.idle()
        // Jump to pane B with only -1.0 unit (-144px).
        service.handleScroll(540f, 500f, 0f, -1.0f)
        main.idle()

        // S1 finishes -> lifts from pane A.
        completeLatestGesture(service)
        assertEquals(afterStart + 1, shadow.gesturesDispatched.size)
        assertFalse(shadow.gesturesDispatched.last().description().getStroke(0).willContinue())

        // Lift finishes -> starts fresh on pane B with ONLY pane B's -144px delta (500 -> 356).
        completeLatestGesture(service)
        assertEquals(afterStart + 2, shadow.gesturesDispatched.size)
        val paneB2 = pathBounds(shadow.gesturesDispatched.last().description().getStroke(0).path)
        assertEquals(500f, paneB2.bottom, 0.5f)
        assertEquals("pane A backlog must be discarded on cursor jump", 356f, paneB2.top, 0.5f)
    }

    @Test
    fun nearEdgeVerticalScrollWithSmallHorizontalDriftPreservesCursorX() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // Cursor at x=180 on 1080px screen (93.6px from minX=86.4px); small -14.4px horizontal drift fits comfortably.
        service.handleScroll(180f, 1200f, -0.1f, -1.0f)
        main.idle()

        assertEquals(1, shadow.gesturesDispatched.size)
        val bounds = pathBounds(shadow.gesturesDispatched[0].description().getStroke(0).path)
        assertEquals("start X must remain at cursor x=180 without jumping into another pane", 180f, bounds.right, 0.5f)
        assertEquals(165.6f, bounds.left, 0.5f)
        assertEquals(1200f, bounds.bottom, 0.5f)
        assertEquals(1056f, bounds.top, 0.5f)
    }

    @Test
    fun missingAndLateCallbacksRecoverWithBoundedLiftAttemptForScrollAndTouch() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        // 1. Missing callback on continuing scroll stroke.
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        assertEquals(1, shadow.gesturesDispatched.size)
        val staleCallback = shadow.gesturesDispatched[0].callback()
        val staleDesc = shadow.gesturesDispatched[0].description()

        // After 1000ms timeout, service must attempt ONE bounded recovery lift instead of abandoning finger down.
        main.idleFor(Duration.ofMillis(1_050))
        assertEquals("timeout must dispatch one bounded recovery lift", 2, shadow.gesturesDispatched.size)
        assertFalse(shadow.gesturesDispatched[1].description().getStroke(0).willContinue())

        // A late callback from the timed-out stroke must be ignored and must not corrupt the recovery lift.
        staleCallback?.onCompleted(staleDesc)
        main.idle()
        assertEquals(2, shadow.gesturesDispatched.size)

        // If the recovery lift also times out, service stops retrying (bounded!) and accepts new inputs cleanly.
        main.idleFor(Duration.ofMillis(1_050))
        assertEquals("recovery must not loop infinitely", 2, shadow.gesturesDispatched.size)

        // 2. Missing callback on active live touch stroke recovers with one bounded lift too.
        service.handleMouseButton(540f, 1200f, 0, true)
        main.idle()
        assertEquals(3, shadow.gesturesDispatched.size)
        assertTrue(shadow.gesturesDispatched[2].description().getStroke(0).willContinue())

        main.idleFor(Duration.ofMillis(1_050))
        assertEquals("touch timeout must dispatch one bounded recovery lift", 4, shadow.gesturesDispatched.size)
        assertFalse(shadow.gesturesDispatched[3].description().getStroke(0).willContinue())
        completeLatestGesture(service)
    }

    @Test
    fun cancelledGestureResetsCleanlyAndRecoversOnNextScroll() {
        val service = createService()
        val main = shadowOf(Looper.getMainLooper())
        val shadow = shadowOf(service)

        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        assertEquals(1, shadow.gesturesDispatched.size)

        // Simulate OS cancelling the active gesture (e.g. user touched the physical screen).
        cancelLatestGesture(service)

        // Next scroll must start a fresh stroke from the anchor instead of failing on continueStroke.
        service.handleScroll(540f, 1200f, 0f, -1.0f)
        main.idle()
        assertEquals(2, shadow.gesturesDispatched.size)
        val recovered = shadow.gesturesDispatched[1].description().getStroke(0)
        assertTrue(recovered.willContinue())
        val bounds = pathBounds(recovered.path)
        assertEquals(1200f, bounds.bottom, 0.5f)
        assertEquals(1056f, bounds.top, 0.5f)
    }
}
