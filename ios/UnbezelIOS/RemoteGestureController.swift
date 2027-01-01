import CoreGraphics
import Foundation
import UIKit

// MARK: - GPU Viewport Transform & Projection Math (Exact Mirror of Rust ViewportTransform)

/// Matches `unbezel_stream_hw::types::ViewportTransform` 1:1.
struct ViewportTransformState: Equatable {
    static let minZoom: Float = 1.0
    static let maxZoom: Float = 4.0
    static let defaultMagnifierZoom: Float = 2.2

    var zoom: Float = 1.0
    var panX: Float = 0.5
    var panY: Float = 0.5
    var magnifierActive: Bool = false
    var magnifierX: Float = 0.5
    var magnifierY: Float = 0.5
    var magnifierZoom: Float = defaultMagnifierZoom

    var isZoomed: Bool { zoom > Self.minZoom + 0.005 }

    mutating func reset() {
        zoom = Self.minZoom
        panX = 0.5
        panY = 0.5
        magnifierActive = false
    }

    func sanitized() -> ViewportTransformState {
        func clampFinite(_ v: Float, _ lo: Float, _ hi: Float, _ fallback: Float) -> Float {
            v.isFinite ? min(max(v, lo), hi) : fallback
        }
        return ViewportTransformState(
            zoom: clampFinite(zoom, Self.minZoom, Self.maxZoom, Self.minZoom),
            panX: clampFinite(panX, 0.0, 1.0, 0.5),
            panY: clampFinite(panY, 0.0, 1.0, 0.5),
            magnifierActive: magnifierActive,
            magnifierX: clampFinite(magnifierX, 0.0, 1.0, 0.5),
            magnifierY: clampFinite(magnifierY, 0.0, 1.0, 0.5),
            magnifierZoom: clampFinite(magnifierZoom, 1.0, 6.0, Self.defaultMagnifierZoom)
        )
    }

    /// Exact mirror of `ViewportTransform::compute_projection` in `crates/unbezel-stream-hw/src/types.rs`.
    func computeProjection(
        srcWidth: CGFloat,
        srcHeight: CGFloat,
        dstWidth: CGFloat,
        dstHeight: CGFloat
    ) -> ViewportProjectionMath {
        let s = sanitized()
        let sw = max(Float(srcWidth), 1.0)
        let sh = max(Float(srcHeight), 1.0)
        let dw = max(Float(dstWidth), 1.0)
        let dh = max(Float(dstHeight), 1.0)

        let baseScale = min(dw / sw, dh / sh)
        let effScale = baseScale * s.zoom
        let uScale = dw / (sw * effScale)
        let vScale = dh / (sh * effScale)

        let uOffset: Float = uScale >= 1.0 ? 0.5 * (1.0 - uScale) : s.panX * (1.0 - uScale)
        let vOffset: Float = vScale >= 1.0 ? 0.5 * (1.0 - vScale) : s.panY * (1.0 - vScale)

        return ViewportProjectionMath(
            uScale: uScale,
            vScale: vScale,
            uOffset: uOffset,
            vOffset: vOffset,
            visibleUMin: min(max(uOffset, 0.0), 1.0),
            visibleVMin: min(max(vOffset, 0.0), 1.0),
            visibleUMax: min(max(uOffset + uScale, 0.0), 1.0),
            visibleVMax: min(max(vOffset + vScale, 0.0), 1.0)
        )
    }

    /// Solves `(panX, panY)` so that remote desktop coordinate `(sourceU, sourceV)` maps to screen
    /// normalized coordinate `(screenX, screenY)` under `targetZoom`.
    static func anchored(
        zoom targetZoom: Float,
        sourceUV: CGPoint,
        screenUV: CGPoint,
        srcSize: CGSize,
        dstSize: CGSize,
        magnifierActive: Bool = false,
        magnifierUV: CGPoint = CGPoint(x: 0.5, y: 0.5)
    ) -> ViewportTransformState {
        let clampedZoom = min(max(targetZoom, minZoom), maxZoom)
        let probe = ViewportTransformState(zoom: clampedZoom, panX: 0.5, panY: 0.5)
        let proj = probe.computeProjection(
            srcWidth: srcSize.width,
            srcHeight: srcSize.height,
            dstWidth: dstSize.width,
            dstHeight: dstSize.height
        )
        let panX: Float
        if proj.uScale < 0.9999 {
            let desiredOffset = Float(sourceUV.x) - Float(screenUV.x) * proj.uScale
            panX = min(max(desiredOffset / (1.0 - proj.uScale), 0.0), 1.0)
        } else {
            panX = 0.5
        }
        let panY: Float
        if proj.vScale < 0.9999 {
            let desiredOffset = Float(sourceUV.y) - Float(screenUV.y) * proj.vScale
            panY = min(max(desiredOffset / (1.0 - proj.vScale), 0.0), 1.0)
        } else {
            panY = 0.5
        }
        return ViewportTransformState(
            zoom: clampedZoom,
            panX: panX,
            panY: panY,
            magnifierActive: magnifierActive,
            magnifierX: Float(min(max(magnifierUV.x, 0.0), 1.0)),
            magnifierY: Float(min(max(magnifierUV.y, 0.0), 1.0)),
            magnifierZoom: defaultMagnifierZoom
        ).sanitized()
    }
}

struct ViewportProjectionMath: Equatable {
    let uScale: Float
    let vScale: Float
    let uOffset: Float
    let vOffset: Float
    let visibleUMin: Float
    let visibleVMin: Float
    let visibleUMax: Float
    let visibleVMax: Float

    /// Maps normalized view coordinates `(sx, sy)` (`0..1`) into remote desktop coordinates `(su, sv)`.
    /// Returns clamped `(su, sv)` and whether the hit fell inside the desktop content rectangle.
    func screenToSourceUV(sx: Float, sy: Float) -> (uv: CGPoint, insideDesktop: Bool) {
        let su = sx * uScale + uOffset
        let sv = sy * vScale + vOffset
        let inside = su >= 0.0 && su <= 1.0 && sv >= 0.0 && sv <= 1.0
        let clamped = CGPoint(
            x: CGFloat(min(max(su, 0.0), 1.0)),
            y: CGFloat(min(max(sv, 0.0), 1.0))
        )
        return (clamped, inside)
    }

    func sourceToScreenUV(su: Float, sv: Float) -> CGPoint {
        let sx = abs(uScale) > 1e-6 ? (su - uOffset) / uScale : 0.5
        let sy = abs(vScale) > 1e-6 ? (sv - vOffset) / vScale : 0.5
        return CGPoint(x: CGFloat(sx), y: CGFloat(sy))
    }
}

// MARK: - UU-Style Mobile Gesture State Machine (Aligned with MobileGesture.tla & mobile_gesture.rs)

enum RemoteGestureMode: String, Equatable {
    case pointer = "trackpad"
    case directTouch = "direct"
}

enum RemoteGestureState: Equatable {
    case idle
    case pendingDisambig
    case pointerMove
    case leftDrag
    case dragLocked
    case twoFingerScroll
    case pinchZoom
    case rightClick
    case threeFingerSwitch
}

enum RemoteGestureInterrupt: Equatable {
    case switchMode
    case appBackground
    case controlEvicted
    case targetSwitch
    case keyboardToggle
    case viewOnly
}

enum RemoteMonitorSwitchDirection: Equatable {
    case previous
    case next
}

/// Callbacks emitted by `RemoteGestureController` to `RemoteView` and Rust hot-path FFI.
struct RemoteGestureCallbacks {
    var onViewportChanged: ((ViewportTransformState) -> Void)?
    var onPointerDelta: ((Float, Float) -> Void)?
    var onRelativeMouseButton: ((UInt8, Bool) -> Void)?
    var onRelativeScroll: ((Float, Float) -> Void)?
    var onAbsolutePointerMove: ((Float, Float) -> Void)?
    var onAbsoluteMouseButton: ((Float, Float, UInt8, Bool) -> Void)?
    var onAbsoluteScroll: ((Float, Float, Float, Float) -> Void)?
    var onFallbackTap: ((Float, Float, UInt8, UInt8) -> Void)?
    var onHardwarePointerStateChanged: ((Bool) -> Void)?
    var onDragLockChanged: ((Bool) -> Void)?
    var onSwitchMonitor: ((RemoteMonitorSwitchDirection) -> Void)?
    var onToggleSoftKeyboard: (() -> Void)?
    var onInterruptReleaseAll: (() -> Void)?
    var onUserActivity: (() -> Void)?
    var onQueryCursorNormalized: (() -> CGPoint?)?
}

/// Deterministic UU-style full-screen mobile remote gesture controller enforcing all four
/// `formal/usp/MobileGesture.tla` invariants (`SingleActiveGesture`, `ZeroStuckButtonsOnInterrupt`,
/// `DragAlwaysPaired`, `ViewOnlyBlocksMutation`).
final class RemoteGestureController {
    // Threshold constants aligned with `crates/unbezel-core/src/mobile_gesture.rs`
    static let disambigWindowSec: CFTimeInterval = 0.080 // 80 ms
    static let pinchSpreadRatioThreshold: CGFloat = 0.08
    static let scrollCentroidThresholdPt: CGFloat = 8.0
    static let threeFingerSwipeThresholdPt: CGFloat = 42.0
    static let pointerLongPressDragSec: CFTimeInterval = 0.320 // 320 ms
    static let directLongPressRightClickSec: CFTimeInterval = 0.400 // 400 ms
    static let doubleTapWindowSec: CFTimeInterval = 0.280 // 280 ms

    var mode: RemoteGestureMode = .pointer
    var isInteractive: Bool = false
    var isViewOnly: Bool = false
    var isUspLive: Bool = false
    var hasRouteToken: Bool = false
    var rightClickMode: Bool = false
    var loupeAssistToggle: Bool = false
    var sourceSize: CGSize = CGSize(width: 1920, height: 1080)
    var viewSize: CGSize = CGSize(width: 390, height: 844)
    var viewport = ViewportTransformState()
    var callbacks = RemoteGestureCallbacks()

    private(set) var state: RemoteGestureState = .idle
    private(set) var leftDown: Bool = false
    private(set) var rightDown: Bool = false
    private(set) var dragOpen: Bool = false

    // Active finger tracking
    private var activeTouches: [UITouch: CGPoint] = [:]
    private var primaryTouch: UITouch?
    private var secondaryTouch: UITouch?
    private var gestureStartTime: CFTimeInterval = 0
    private var gestureStartPoint: CGPoint = .zero
    private var totalTravelPt: CGFloat = 0
    private var maxFingerCount: Int = 0

    // Two-finger disambiguation & pinch anchor
    private var disambigStartTime: CFTimeInterval = 0
    private var disambigInitialCentroid: CGPoint = .zero
    private var disambigInitialDistance: CGFloat = 1.0
    private var disambigPrevCentroid: CGPoint = .zero
    private var pinchInitialZoom: Float = 1.0
    private var pinchAnchorSourceUV: CGPoint = CGPoint(x: 0.5, y: 0.5)

    // One-finger hold + second-finger tap (UU combo right-click)
    private var secondFingerDownTime: CFTimeInterval = 0
    private var secondFingerDownPoint: CGPoint = .zero
    private var secondFingerTravelPt: CGFloat = 0
    private var comboRightClickArmed: Bool = false
    private var comboRightClickFired: Bool = false

    // Double-tap-and-hold drag & double-tap timing
    private var lastSingleTapTime: CFTimeInterval = 0
    private var lastSingleTapPoint: CGPoint = .zero
    private var doubleTapHoldPending: Bool = false

    // Long-press timers & DirectTouch GPU magnifier
    private var longPressWorkItem: DispatchWorkItem?
    private var directLongPressArmed: Bool = false
    private var directLongPressAnchorPoint: CGPoint = .zero
    private var directMagnifierActive: Bool = false
    private var directDragActive: Bool = false
    private var lastDirectNormalized = CGPoint(x: 0.5, y: 0.5)

    // Three-finger tracking
    private var threeFingerStartCentroid: CGPoint = .zero
    private var threeFingerSwiped: Bool = false

    // Edge-follow cursor state (normalized remote desktop coordinates)
    private var trackedCursorNormalized = CGPoint(x: 0.5, y: 0.5)

    // Haptics
    private let lightHaptic = UIImpactFeedbackGenerator(style: .light)

    // MARK: - External Controls & Atomic Interrupts

    func syncViewport(_ next: ViewportTransformState, notify: Bool = true) {
        let clean = next.sanitized()
        if clean != viewport {
            viewport = clean
            if notify {
                callbacks.onViewportChanged?(clean)
            }
        }
    }

    func setDragLocked(_ locked: Bool) {
        if locked {
            guard isInteractive, !isViewOnly else { return }
            if state == .dragLocked { return }
            cancelLongPressTimer()
            if !leftDown {
                emitMouseButton(button: 0, down: true, normalized: lastDirectNormalized)
            }
            leftDown = true
            dragOpen = true
            state = .dragLocked
            callbacks.onDragLockChanged?(true)
        } else {
            endDragIfOpen()
        }
    }

    /// Atomically clears every active gesture, releases held mouse buttons, hides GPU magnifier,
    /// and notifies host (`ZeroStuckButtonsOnInterrupt`).
    func interrupt(_ reason: RemoteGestureInterrupt) {
        cancelLongPressTimer()
        activeTouches.removeAll()
        primaryTouch = nil
        secondaryTouch = nil
        doubleTapHoldPending = false
        comboRightClickArmed = false
        comboRightClickFired = false
        directLongPressArmed = false
        directDragActive = false
        threeFingerSwiped = false

        if directMagnifierActive || viewport.magnifierActive {
            directMagnifierActive = false
            var next = viewport
            next.magnifierActive = false
            syncViewport(next)
        }

        let hadLeft = leftDown
        let hadRight = rightDown
        let wasDragLocked = (state == .dragLocked)

        leftDown = false
        rightDown = false
        dragOpen = false
        state = .idle

        if hadLeft {
            emitMouseButton(button: 0, down: false, normalized: lastDirectNormalized)
        }
        if hadRight {
            emitMouseButton(button: 1, down: false, normalized: lastDirectNormalized)
        }
        if wasDragLocked {
            callbacks.onDragLockChanged?(false)
        }

        if reason == .switchMode || reason == .targetSwitch {
            lastSingleTapTime = 0
        }

        callbacks.onInterruptReleaseAll?()
    }

    // MARK: - Touch Entrypoints

    func touchesBegan(_ touches: [UITouch], in view: UIView) {
        callbacks.onHardwarePointerStateChanged?(false)
        callbacks.onUserActivity?()
        viewSize = view.bounds.size

        let now = CACurrentMediaTime()
        let wasEmpty = activeTouches.isEmpty

        for touch in touches {
            activeTouches[touch] = touch.location(in: view)
        }

        let count = activeTouches.count
        maxFingerCount = max(maxFingerCount, count)

        if wasEmpty && count == 1, let first = touches.first {
            primaryTouch = first
            secondaryTouch = nil
            let pt = first.location(in: view)
            gestureStartTime = now
            gestureStartPoint = pt
            totalTravelPt = 0
            maxFingerCount = 1
            comboRightClickArmed = false
            comboRightClickFired = false
            directLongPressArmed = false
            directDragActive = false
            threeFingerSwiped = false

            if state == .dragLocked {
                // Keep DragLocked active so the user can reposition finger across multiple swipes!
                return
            }

            if mode == .pointer {
                // Check double-tap-and-hold window for Pointer-mode left drag
                let withinDoubleTap = (now - lastSingleTapTime) <= Self.doubleTapWindowSec
                    && hypot(pt.x - lastSingleTapPoint.x, pt.y - lastSingleTapPoint.y) <= 34.0
                doubleTapHoldPending = withinDoubleTap && isInteractive && !isViewOnly
                if doubleTapHoldPending {
                    scheduleDoubleTapHoldDragTimer()
                } else {
                    schedulePointerLongPressDragTimer()
                }
            } else {
                // DirectTouch mode
                doubleTapHoldPending = false
                let norm = screenPointToSourceUV(pt).uv
                lastDirectNormalized = norm
                if loupeAssistToggle && isInteractive && !isViewOnly {
                    activateDirectMagnifier(at: norm)
                    callbacks.onAbsolutePointerMove?(Float(norm.x), Float(norm.y))
                } else if isInteractive && !isViewOnly {
                    scheduleDirectLongPressTimer(at: pt)
                }
            }
            return
        }

        // Second finger landed while first finger is already down (or two fingers landed simultaneously)
        if count == 2 {
            cancelLongPressTimer()
            doubleTapHoldPending = false
            disableDirectMagnifierIfNeeded()

            // If we were dragging with 1 finger in direct/pointer mode, cleanly end drag before 2-finger gesture
            if state == .leftDrag {
                endDragIfOpen()
            }

            let pts = Array(activeTouches.values)
            guard pts.count >= 2 else { return }

            // Detect UU 1-finger-hold + 2nd-finger-tap combo right-click:
            // If primary finger was already resting (>60ms) before 2nd finger landed.
            if !wasEmpty, let newlyAdded = touches.first(where: { $0 !== primaryTouch }) {
                secondaryTouch = newlyAdded
                secondFingerDownTime = now
                secondFingerDownPoint = newlyAdded.location(in: view)
                secondFingerTravelPt = 0
                comboRightClickArmed = (now - gestureStartTime) >= 0.055 && totalTravelPt < 18.0
                comboRightClickFired = false
            } else {
                comboRightClickArmed = false
                comboRightClickFired = false
            }

            if state == .idle || state == .pointerMove {
                beginTwoFingerDisambig(p1: pts[0], p2: pts[1], now: now)
            }
            return
        }

        // Three fingers landed -> monitor switch / keyboard toggle
        if count >= 3 {
            cancelLongPressTimer()
            doubleTapHoldPending = false
            comboRightClickArmed = false
            disableDirectMagnifierIfNeeded()
            if state == .leftDrag {
                endDragIfOpen()
            }
            if state == .idle || state == .pendingDisambig || state == .pointerMove {
                state = .threeFingerSwitch
                threeFingerStartCentroid = centroid(of: Array(activeTouches.values))
                threeFingerSwiped = false
            }
        }
    }

    func touchesMoved(_ touches: [UITouch], in view: UIView) {
        guard !activeTouches.isEmpty else { return }
        viewSize = view.bounds.size
        let now = CACurrentMediaTime()

        // Snapshot previous positions for moved touches
        var prevPositions: [UITouch: CGPoint] = [:]
        for touch in touches {
            if let prev = activeTouches[touch] {
                prevPositions[touch] = prev
            }
            activeTouches[touch] = touch.location(in: view)
        }

        // Three-finger horizontal swipe -> monitor switch (allowed even in viewOnly)
        if activeTouches.count >= 3 || state == .threeFingerSwitch {
            guard activeTouches.count >= 3 else { return }
            let curCentroid = centroid(of: Array(activeTouches.values))
            let dx = curCentroid.x - threeFingerStartCentroid.x
            let dy = curCentroid.y - threeFingerStartCentroid.y
            if !threeFingerSwiped && abs(dx) >= Self.threeFingerSwipeThresholdPt && abs(dx) > abs(dy) * 1.25 {
                threeFingerSwiped = true
                lightHaptic.impactOccurred()
                let dir: RemoteMonitorSwitchDirection = dx > 0 ? .next : .previous
                callbacks.onSwitchMonitor?(dir)
            }
            return
        }

        // Two-finger gestures: 80ms disambiguation -> PinchZoom or TwoFingerScroll / Pan
        if activeTouches.count == 2 {
            if let sec = secondaryTouch, let prev = prevPositions[sec], let cur = activeTouches[sec] {
                secondFingerTravelPt += hypot(cur.x - prev.x, cur.y - prev.y)
                if secondFingerTravelPt > 16.0 {
                    comboRightClickArmed = false
                }
            }
            let pts = Array(activeTouches.values)
            guard pts.count == 2 else { return }
            handleTwoFingerMove(p1: pts[0], p2: pts[1], now: now)
            return
        }

        // Single-finger movement
        guard activeTouches.count == 1,
              let touch = touches.first ?? primaryTouch,
              let prev = prevPositions[touch],
              let cur = activeTouches[touch] else { return }

        let dx = cur.x - prev.x
        let dy = cur.y - prev.y
        totalTravelPt += hypot(dx, dy)

        // If viewOnly and zoomed > 1.0, single-finger pans local GPU viewport smoothly (never mutates remote!)
        if isViewOnly || !isInteractive {
            if viewport.isZoomed {
                state = .pointerMove
                applyLocalViewportPan(screenDx: dx, screenDy: dy)
            }
            return
        }

        if mode == .pointer {
            handlePointerModeSingleMove(dx: dx, dy: dy, cur: cur)
        } else {
            handleDirectModeSingleMove(dx: dx, dy: dy, cur: cur)
        }
    }

    func touchesEnded(_ touches: [UITouch], in view: UIView) {
        viewSize = view.bounds.size
        let now = CACurrentMediaTime()
        var lastEndedPoint = gestureStartPoint

        // Check UU 1-finger hold + 2nd-finger tap right-click BEFORE removing from activeTouches
        if activeTouches.count == 2,
           comboRightClickArmed,
           !comboRightClickFired,
           let sec = secondaryTouch,
           touches.contains(sec),
           !touches.contains(where: { $0 === primaryTouch }) {
            let heldSec = now - secondFingerDownTime
            if heldSec <= 0.28 && secondFingerTravelPt <= 16.0 && isInteractive && !isViewOnly {
                comboRightClickFired = true
                comboRightClickArmed = false
                let targetNorm: CGPoint
                if mode == .directTouch, let pTouch = primaryTouch, let pLoc = activeTouches[pTouch] {
                    targetNorm = screenPointToSourceUV(pLoc).uv
                } else {
                    targetNorm = lastDirectNormalized
                }
                emitClick(button: 1, count: 1, normalized: targetNorm)
                lightHaptic.impactOccurred()
                state = .rightClick
            }
        }

        for touch in touches {
            lastEndedPoint = touch.location(in: view)
            activeTouches.removeValue(forKey: touch)
            if touch === secondaryTouch {
                secondaryTouch = nil
            }
            if touch === primaryTouch {
                primaryTouch = activeTouches.keys.first
            }
        }

        // Wait until all fingers are lifted before concluding single/multi-finger gesture
        if !activeTouches.isEmpty {
            if activeTouches.count == 1 && (state == .pinchZoom || state == .twoFingerScroll) {
                // Prevent a leftover finger after pinch/scroll from suddenly jumping the cursor
                cancelLongPressTimer()
                doubleTapHoldPending = false
            }
            return
        }

        cancelLongPressTimer()
        let elapsed = now - gestureStartTime
        let wasDoubleTapHoldPending = doubleTapHoldPending
        doubleTapHoldPending = false

        defer {
            maxFingerCount = 0
            totalTravelPt = 0
            comboRightClickArmed = false
            comboRightClickFired = false
            directLongPressArmed = false
            directDragActive = false
            threeFingerSwiped = false
            if state != .dragLocked {
                state = .idle
            }
        }

        // If DragLocked is active, a quick single-finger tap ends drag lock cleanly
        if state == .dragLocked {
            if maxFingerCount == 1 && totalTravelPt < 10.0 && elapsed < 0.30 {
                endDragIfOpen()
            }
            return
        }

        // Three-finger tap -> toggle soft keyboard
        if state == .threeFingerSwitch {
            if !threeFingerSwiped && elapsed <= 0.34 && totalTravelPt <= 24.0 {
                callbacks.onToggleSoftKeyboard?()
            }
            return
        }

        // Pair-terminate any active left drag (`DragAlwaysPaired`)
        if state == .leftDrag || directDragActive {
            endDragIfOpen()
            return
        }

        // If combo right-click already fired, nothing more to emit on lift
        if comboRightClickFired || state == .rightClick {
            if rightDown {
                rightDown = false
                emitMouseButton(button: 1, down: false, normalized: lastDirectNormalized)
            }
            return
        }

        // Conclude PinchZoom or TwoFingerScroll cleanly
        if state == .pinchZoom || state == .twoFingerScroll {
            return
        }

        // Two-finger tap -> primary right-click gesture!
        if maxFingerCount == 2 && totalTravelPt <= 16.0 && elapsed <= 0.34 {
            if isInteractive && !isViewOnly {
                let norm = mode == .directTouch
                    ? screenPointToSourceUV(disambigInitialCentroid).uv
                    : lastDirectNormalized
                emitClick(button: 1, count: 1, normalized: norm)
                lightHaptic.impactOccurred()
            }
            return
        }

        // DirectTouch GPU magnifier release -> commit aimed click and hide magnifier
        if directMagnifierActive {
            disableDirectMagnifierIfNeeded()
            if isInteractive && !isViewOnly {
                let endNorm = screenPointToSourceUV(lastEndedPoint).uv
                lastDirectNormalized = endNorm
                let btn: UInt8 = rightClickMode ? 1 : 0
                emitClick(button: btn, count: 1, normalized: endNorm)
            }
            return
        }

        // DirectTouch stationary long-press (>=400ms) lifted without sliding -> right-click!
        if mode == .directTouch && directLongPressArmed {
            if isInteractive && !isViewOnly {
                let endNorm = screenPointToSourceUV(lastEndedPoint).uv
                lastDirectNormalized = endNorm
                emitClick(button: 1, count: 1, normalized: endNorm)
            }
            return
        }

        // Single-finger tap / double-tap
        if maxFingerCount == 1 && totalTravelPt <= 12.0 && elapsed <= 0.34 {
            guard isInteractive && !isViewOnly else { return }
            let btn: UInt8 = rightClickMode ? 1 : 0
            if mode == .pointer {
                if wasDoubleTapHoldPending {
                    // Complete double-click!
                    lastSingleTapTime = 0
                    emitClick(button: btn, count: 1, normalized: lastDirectNormalized)
                } else {
                    lastSingleTapTime = now
                    lastSingleTapPoint = lastEndedPoint
                    emitClick(button: btn, count: 1, normalized: lastDirectNormalized)
                }
            } else {
                let endNorm = screenPointToSourceUV(lastEndedPoint).uv
                lastDirectNormalized = endNorm
                let isDoubleTap = (now - lastSingleTapTime) <= Self.doubleTapWindowSec
                    && hypot(lastEndedPoint.x - lastSingleTapPoint.x, lastEndedPoint.y - lastSingleTapPoint.y) <= 28.0
                lastSingleTapTime = isDoubleTap ? 0 : now
                lastSingleTapPoint = lastEndedPoint
                emitClick(button: btn, count: isDoubleTap ? 2 : 1, normalized: endNorm)
            }
        }
    }

    func touchesCancelled() {
        interrupt(.appBackground)
    }

    // MARK: - Pointer Mode Single-Finger Logic

    private func handlePointerModeSingleMove(dx: CGFloat, dy: CGFloat, cur: CGPoint) {
        if doubleTapHoldPending && hypot(cur.x - gestureStartPoint.x, cur.y - gestureStartPoint.y) > 7.0 {
            // Double-tap second-down + immediate slide -> enter LeftDrag!
            cancelLongPressTimer()
            doubleTapHoldPending = false
            beginLeftDrag(at: lastDirectNormalized)
        } else if totalTravelPt > 10.0 && state != .leftDrag && state != .dragLocked {
            cancelLongPressTimer()
        }

        if state == .idle {
            state = .pointerMove
        }

        // Subtle pointer acceleration tuned for full-screen mobile trackpad feel
        let speed = hypot(dx, dy)
        let accel: CGFloat = speed < 3.0 ? 0.95 : (speed < 12.0 ? 1.35 : 1.85)
        let zoomDamp: CGFloat = 1.0 / CGFloat(max(viewport.zoom * 0.65, 1.0))
        let scale = accel * zoomDamp
        let sendDx = Float(dx * scale)
        let sendDy = Float(dy * scale)

        guard abs(sendDx) > 0.001 || abs(sendDy) > 0.001 else { return }

        if hasRouteToken && isUspLive {
            callbacks.onPointerDelta?(sendDx, sendDy)
        } else {
            // Fallback normalized pointer move when route_token is unavailable
            let w = max(viewSize.width, 1.0)
            let h = max(viewSize.height, 1.0)
            let next = CGPoint(
                x: min(max(trackedCursorNormalized.x + CGFloat(sendDx) / w, 0), 1),
                y: min(max(trackedCursorNormalized.y + CGFloat(sendDy) / h, 0), 1)
            )
            trackedCursorNormalized = next
            lastDirectNormalized = next
            callbacks.onAbsolutePointerMove?(Float(next.x), Float(next.y))
        }

        // Edge-follow viewport panning when zoomed > 1.0x
        if viewport.isZoomed {
            updateEdgeFollowPan(deltaDx: sendDx, deltaDy: sendDy)
        }
    }

    private func updateEdgeFollowPan(deltaDx: Float, deltaDy: Float) {
        let cursorNorm: CGPoint
        if let live = callbacks.onQueryCursorNormalized?() {
            trackedCursorNormalized = live
            cursorNorm = live
        } else {
            let sw = max(Float(sourceSize.width), 1.0)
            let sh = max(Float(sourceSize.height), 1.0)
            trackedCursorNormalized = CGPoint(
                x: min(max(trackedCursorNormalized.x + CGFloat(deltaDx / sw), 0), 1),
                y: min(max(trackedCursorNormalized.y + CGFloat(deltaDy / sh), 0), 1)
            )
            cursorNorm = trackedCursorNormalized
        }

        let proj = viewport.computeProjection(
            srcWidth: sourceSize.width,
            srcHeight: sourceSize.height,
            dstWidth: viewSize.width,
            dstHeight: viewSize.height
        )
        let screenUV = proj.sourceToScreenUV(su: Float(cursorNorm.x), sv: Float(cursorNorm.y))
        let margin: CGFloat = 0.14
        var targetScreenX = screenUV.x
        var targetScreenY = screenUV.y
        var needsPan = false

        if screenUV.x < margin {
            targetScreenX = margin
            needsPan = true
        } else if screenUV.x > 1.0 - margin {
            targetScreenX = 1.0 - margin
            needsPan = true
        }
        if screenUV.y < margin {
            targetScreenY = margin
            needsPan = true
        } else if screenUV.y > 1.0 - margin {
            targetScreenY = 1.0 - margin
            needsPan = true
        }

        if needsPan {
            let desired = ViewportTransformState.anchored(
                zoom: viewport.zoom,
                sourceUV: cursorNorm,
                screenUV: CGPoint(x: targetScreenX, y: targetScreenY),
                srcSize: sourceSize,
                dstSize: viewSize,
                magnifierActive: viewport.magnifierActive,
                magnifierUV: CGPoint(x: CGFloat(viewport.magnifierX), y: CGFloat(viewport.magnifierY))
            )
            // Smooth interpolation prevents jarring jumps
            let alpha: Float = 0.35
            var blended = viewport
            blended.panX = viewport.panX + (desired.panX - viewport.panX) * alpha
            blended.panY = viewport.panY + (desired.panY - viewport.panY) * alpha
            syncViewport(blended)
        }
    }

    // MARK: - DirectTouch Mode Single-Finger Logic

    private func handleDirectModeSingleMove(dx: CGFloat, dy: CGFloat, cur: CGPoint) {
        let norm = screenPointToSourceUV(cur).uv
        lastDirectNormalized = norm

        // If GPU precision magnifier is already active, track smoothly
        if directMagnifierActive {
            activateDirectMagnifier(at: norm)
            callbacks.onAbsolutePointerMove?(Float(norm.x), Float(norm.y))
            return
        }

        // If long-press (>=400ms) was armed and user starts micro-moving (>6pt),
        // seamlessly engage GPU 2.2x circular precision magnifier!
        if directLongPressArmed {
            let microDist = hypot(cur.x - directLongPressAnchorPoint.x, cur.y - directLongPressAnchorPoint.y)
            if microDist > 6.0 {
                directLongPressArmed = false
                activateDirectMagnifier(at: norm)
                callbacks.onAbsolutePointerMove?(Float(norm.x), Float(norm.y))
            }
            return
        }

        // Short-press + immediate slide (>9pt) -> LeftDrag (window drag / marquee select)!
        let startDist = hypot(cur.x - gestureStartPoint.x, cur.y - gestureStartPoint.y)
        if startDist > 9.0 {
            cancelLongPressTimer()
            if !directDragActive && state != .leftDrag {
                directDragActive = true
                let startNorm = screenPointToSourceUV(gestureStartPoint).uv
                callbacks.onAbsolutePointerMove?(Float(startNorm.x), Float(startNorm.y))
                beginLeftDrag(at: startNorm)
            }
            callbacks.onAbsolutePointerMove?(Float(norm.x), Float(norm.y))
        }
    }

    // MARK: - Two-Finger Disambiguation (80ms) -> PinchZoom vs TwoFingerScroll

    private func beginTwoFingerDisambig(p1: CGPoint, p2: CGPoint, now: CFTimeInterval) {
        state = .pendingDisambig
        disambigStartTime = now
        let mid = CGPoint(x: (p1.x + p2.x) * 0.5, y: (p1.y + p2.y) * 0.5)
        disambigInitialCentroid = mid
        disambigPrevCentroid = mid
        disambigInitialDistance = max(hypot(p2.x - p1.x, p2.y - p1.y), 1.0)
        pinchInitialZoom = viewport.zoom
        pinchAnchorSourceUV = screenPointToSourceUV(mid).uv
    }

    private func handleTwoFingerMove(p1: CGPoint, p2: CGPoint, now: CFTimeInterval) {
        let curCentroid = CGPoint(x: (p1.x + p2.x) * 0.5, y: (p1.y + p2.y) * 0.5)
        let curDistance = max(hypot(p2.x - p1.x, p2.y - p1.y), 1.0)
        let stepDx = curCentroid.x - disambigPrevCentroid.x
        let stepDy = curCentroid.y - disambigPrevCentroid.y
        disambigPrevCentroid = curCentroid
        totalTravelPt += hypot(stepDx, stepDy)

        if state == .pendingDisambig {
            let spreadDelta = abs(curDistance - disambigInitialDistance)
            let spreadRatio = spreadDelta / max(disambigInitialDistance, 24.0)
            let totalDx = curCentroid.x - disambigInitialCentroid.x
            let totalDy = curCentroid.y - disambigInitialCentroid.y
            let centroidDist = hypot(totalDx, totalDy)
            let elapsed = now - disambigStartTime

            // Spread rate dominates centroid travel -> PinchZoom (permitted in viewOnly!)
            if spreadRatio >= Self.pinchSpreadRatioThreshold && spreadDelta > centroidDist * 0.65 {
                comboRightClickArmed = false
                state = .pinchZoom
                applyPinch(curDistance: curDistance, curCentroid: curCentroid)
                return
            }

            // Centroid travel dominates with stable spread -> TwoFingerScroll (or local pan in viewOnly/zoomed direct)
            if centroidDist >= Self.scrollCentroidThresholdPt && spreadRatio < Self.pinchSpreadRatioThreshold {
                comboRightClickArmed = false
                resolveTwoFingerPanOrScroll(dx: totalDx, dy: totalDy, centroid: curCentroid)
                return
            }

            // Strict 80 ms disambiguation deadline tie-break
            if elapsed >= Self.disambigWindowSec {
                if spreadDelta > centroidDist && spreadDelta > 2.0 {
                    comboRightClickArmed = false
                    state = .pinchZoom
                    applyPinch(curDistance: curDistance, curCentroid: curCentroid)
                } else if centroidDist > 2.0 {
                    comboRightClickArmed = false
                    resolveTwoFingerPanOrScroll(dx: totalDx, dy: totalDy, centroid: curCentroid)
                }
            }
            return
        }

        if state == .pinchZoom {
            applyPinch(curDistance: curDistance, curCentroid: curCentroid)
        } else if state == .twoFingerScroll {
            if isViewOnly || !isInteractive || (mode == .directTouch && viewport.isZoomed) {
                applyLocalViewportPan(screenDx: stepDx, screenDy: stepDy)
            } else {
                emitScroll(dx: Float(stepDx / 11.0), dy: Float(stepDy / 11.0), screenCentroid: curCentroid)
            }
        }
    }

    private func resolveTwoFingerPanOrScroll(dx: CGFloat, dy: CGFloat, centroid: CGPoint) {
        if isViewOnly || !isInteractive {
            // ViewOnlyBlocksMutation: never emit remote scroll, pan local viewport instead
            applyLocalViewportPan(screenDx: dx, screenDy: dy)
            state = .twoFingerScroll
            return
        }
        state = .twoFingerScroll
        if mode == .directTouch && viewport.isZoomed {
            applyLocalViewportPan(screenDx: dx, screenDy: dy)
        } else {
            emitScroll(dx: Float(dx / 11.0), dy: Float(dy / 11.0), screenCentroid: centroid)
        }
    }

    private func applyPinch(curDistance: CGFloat, curCentroid: CGPoint) {
        let ratio = Float(curDistance / max(disambigInitialDistance, 1.0))
        let targetZoom = min(max(pinchInitialZoom * ratio, ViewportTransformState.minZoom), ViewportTransformState.maxZoom)
        let screenUV = CGPoint(
            x: curCentroid.x / max(viewSize.width, 1.0),
            y: curCentroid.y / max(viewSize.height, 1.0)
        )
        let next = ViewportTransformState.anchored(
            zoom: targetZoom,
            sourceUV: pinchAnchorSourceUV,
            screenUV: screenUV,
            srcSize: sourceSize,
            dstSize: viewSize
        )
        syncViewport(next)
    }

    private func applyLocalViewportPan(screenDx: CGFloat, screenDy: CGFloat) {
        guard viewport.isZoomed else { return }
        let proj = viewport.computeProjection(
            srcWidth: sourceSize.width,
            srcHeight: sourceSize.height,
            dstWidth: viewSize.width,
            dstHeight: viewSize.height
        )
        var next = viewport
        let dw = max(viewSize.width, 1.0)
        let dh = max(viewSize.height, 1.0)
        if proj.uScale < 0.9999 {
            let deltaU = -Float(screenDx / dw) * proj.uScale
            next.panX = min(max(viewport.panX + deltaU / (1.0 - proj.uScale), 0.0), 1.0)
        }
        if proj.vScale < 0.9999 {
            let deltaV = -Float(screenDy / dh) * proj.vScale
            next.panY = min(max(viewport.panY + deltaV / (1.0 - proj.vScale), 0.0), 1.0)
        }
        syncViewport(next)
    }

    // MARK: - Drag & Long-Press Timers

    private func beginLeftDrag(at normalized: CGPoint) {
        guard isInteractive && !isViewOnly else { return }
        state = .leftDrag
        leftDown = true
        dragOpen = true
        emitMouseButton(button: 0, down: true, normalized: normalized)
    }

    private func endDragIfOpen() {
        let wasDragLocked = (state == .dragLocked)
        let hadLeft = leftDown
        leftDown = false
        dragOpen = false
        directDragActive = false
        if state == .leftDrag || state == .dragLocked {
            state = .idle
        }
        if hadLeft {
            emitMouseButton(button: 0, down: false, normalized: lastDirectNormalized)
        }
        if wasDragLocked {
            callbacks.onDragLockChanged?(false)
        }
    }

    private func schedulePointerLongPressDragTimer() {
        cancelLongPressTimer()
        let item = DispatchWorkItem { [weak self] in
            guard let self,
                  self.mode == .pointer,
                  self.isInteractive,
                  !self.isViewOnly,
                  self.activeTouches.count == 1,
                  self.state == .idle || self.state == .pointerMove,
                  self.totalTravelPt <= 10.0 else { return }
            self.lightHaptic.impactOccurred()
            self.beginLeftDrag(at: self.lastDirectNormalized)
        }
        longPressWorkItem = item
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.pointerLongPressDragSec, execute: item)
    }

    private func scheduleDoubleTapHoldDragTimer() {
        cancelLongPressTimer()
        let item = DispatchWorkItem { [weak self] in
            guard let self,
                  self.mode == .pointer,
                  self.doubleTapHoldPending,
                  self.isInteractive,
                  !self.isViewOnly,
                  self.activeTouches.count == 1 else { return }
            self.doubleTapHoldPending = false
            self.lightHaptic.impactOccurred()
            self.beginLeftDrag(at: self.lastDirectNormalized)
        }
        longPressWorkItem = item
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.145, execute: item)
    }

    private func scheduleDirectLongPressTimer(at startPt: CGPoint) {
        cancelLongPressTimer()
        let item = DispatchWorkItem { [weak self] in
            guard let self,
                  self.mode == .directTouch,
                  self.isInteractive,
                  !self.isViewOnly,
                  self.activeTouches.count == 1,
                  !self.directDragActive,
                  self.totalTravelPt <= 10.0 else { return }
            self.directLongPressArmed = true
            self.directLongPressAnchorPoint = self.activeTouches.values.first ?? startPt
            self.lightHaptic.impactOccurred()
        }
        longPressWorkItem = item
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.directLongPressRightClickSec, execute: item)
    }

    private func cancelLongPressTimer() {
        longPressWorkItem?.cancel()
        longPressWorkItem = nil
    }

    private func activateDirectMagnifier(at norm: CGPoint) {
        directMagnifierActive = true
        var next = viewport
        next.magnifierActive = true
        next.magnifierX = Float(min(max(norm.x, 0.0), 1.0))
        next.magnifierY = Float(min(max(norm.y, 0.0), 1.0))
        next.magnifierZoom = ViewportTransformState.defaultMagnifierZoom
        syncViewport(next)
    }

    private func disableDirectMagnifierIfNeeded() {
        guard directMagnifierActive || viewport.magnifierActive else { return }
        directMagnifierActive = false
        var next = viewport
        next.magnifierActive = false
        syncViewport(next)
    }

    // MARK: - Emission Helpers

    func screenPointToSourceUV(_ pt: CGPoint) -> (uv: CGPoint, insideDesktop: Bool) {
        let sx = Float(pt.x / max(viewSize.width, 1.0))
        let sy = Float(pt.y / max(viewSize.height, 1.0))
        let proj = viewport.computeProjection(
            srcWidth: sourceSize.width,
            srcHeight: sourceSize.height,
            dstWidth: viewSize.width,
            dstHeight: viewSize.height
        )
        return proj.screenToSourceUV(sx: sx, sy: sy)
    }

    private func emitMouseButton(button: UInt8, down: Bool, normalized: CGPoint) {
        if mode == .pointer && hasRouteToken && isUspLive {
            callbacks.onRelativeMouseButton?(button, down)
        } else {
            callbacks.onAbsoluteMouseButton?(Float(normalized.x), Float(normalized.y), button, down)
        }
    }

    private func emitClick(button: UInt8, count: UInt8, normalized: CGPoint) {
        if mode == .pointer && hasRouteToken && isUspLive {
            let repeats = max(Int(count), 1)
            for _ in 0..<repeats {
                callbacks.onRelativeMouseButton?(button, true)
                callbacks.onRelativeMouseButton?(button, false)
            }
        } else if isUspLive {
            let nx = Float(normalized.x)
            let ny = Float(normalized.y)
            callbacks.onAbsolutePointerMove?(nx, ny)
            let repeats = max(Int(count), 1)
            for _ in 0..<repeats {
                callbacks.onAbsoluteMouseButton?(nx, ny, button, true)
                callbacks.onAbsoluteMouseButton?(nx, ny, button, false)
            }
        } else {
            callbacks.onFallbackTap?(Float(normalized.x), Float(normalized.y), button, count)
        }
    }

    private func emitScroll(dx: Float, dy: Float, screenCentroid: CGPoint) {
        guard abs(dx) > 0.001 || abs(dy) > 0.001 else { return }
        if mode == .pointer && hasRouteToken && isUspLive {
            callbacks.onRelativeScroll?(dx, dy)
        } else {
            let norm = screenPointToSourceUV(screenCentroid).uv
            callbacks.onAbsoluteScroll?(Float(norm.x), Float(norm.y), dx, dy)
        }
    }

    private func centroid(of points: [CGPoint]) -> CGPoint {
        guard !points.isEmpty else { return .zero }
        let count = CGFloat(points.count)
        let sx = points.reduce(CGFloat(0)) { $0 + $1.x }
        let sy = points.reduce(CGFloat(0)) { $0 + $1.y }
        return CGPoint(x: sx / count, y: sy / count)
    }
}
