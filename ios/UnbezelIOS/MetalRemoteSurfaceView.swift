import CoreGraphics
import Metal
import QuartzCore
import SwiftUI
import UIKit

/// Zero-copy `CAMetalLayer` full-screen rendering host + unified UU-style touch & iPadOS external
/// hardware keyboard/mouse/trackpad surface.
///
/// Enforces `MobileLifecycle.tla::NoGpuSubmitAfterDetach` by synchronously draining and detaching
/// the `CAMetalLayer` whenever `isAppForeground == false`, `window == nil`, or the view tears down.
struct MetalRemoteSurfaceView: UIViewRepresentable {
    let isAppForeground: Bool
    let isMetalPresentationVisible: Bool
    let isInteractive: Bool
    let isViewOnly: Bool
    let gestureMode: RemoteGestureMode
    let isUspLive: Bool
    let hasRouteToken: Bool
    let rightClickMode: Bool
    let loupeAssistToggle: Bool
    let isTyping: Bool
    let sourceSize: CGSize
    let viewportTransform: ViewportTransformState
    let gestureController: RemoteGestureController

    let onSurfaceAttachedChanged: (Bool) -> Void
    let onDrawableSizeChanged: (CGSize) -> Void
    let onHardwarePointerStateChanged: (Bool) -> Void
    let onHardwarePointerMove: (Float, Float) -> Void
    let onHardwareMouseButton: (Float, Float, UInt8, Bool) -> Void
    let onHardwareScroll: (Float, Float, Float, Float) -> Void
    let onHardwareKey: (String, Bool) -> Void
    let onOptionSpace: () -> Void
    let onDoubleEscape: () -> Void

    func makeUIView(context: Context) -> MetalRemoteHostUIView {
        let view = MetalRemoteHostUIView(gestureController: gestureController)
        apply(to: view)
        return view
    }

    func updateUIView(_ uiView: MetalRemoteHostUIView, context: Context) {
        apply(to: uiView)
    }

    static func dismantleUIView(_ uiView: MetalRemoteHostUIView, coordinator: ()) {
        uiView.detachSynchronouslyAndClearInput()
    }

    private func apply(to view: MetalRemoteHostUIView) {
        view.isInteractive = isInteractive
        view.isViewOnly = isViewOnly
        view.isTyping = isTyping
        view.sourceSize = sourceSize
        view.onSurfaceAttachedChanged = onSurfaceAttachedChanged
        view.onDrawableSizeChanged = onDrawableSizeChanged
        view.onHardwarePointerStateChanged = onHardwarePointerStateChanged
        view.onHardwarePointerMove = onHardwarePointerMove
        view.onHardwareMouseButton = onHardwareMouseButton
        view.onHardwareScroll = onHardwareScroll
        view.onHardwareKey = onHardwareKey
        view.onOptionSpace = onOptionSpace
        view.onDoubleEscape = onDoubleEscape

        gestureController.isInteractive = isInteractive
        gestureController.isViewOnly = isViewOnly
        gestureController.mode = gestureMode
        gestureController.isUspLive = isUspLive
        gestureController.hasRouteToken = hasRouteToken
        gestureController.rightClickMode = rightClickMode
        gestureController.loupeAssistToggle = loupeAssistToggle
        gestureController.sourceSize = sourceSize
        gestureController.syncViewport(viewportTransform, notify: false)

        view.setMetalLayerPresentationVisible(isMetalPresentationVisible)
        view.syncForegroundAttachment(isAppForeground)
        view.syncFirstResponderState()
    }
}

final class MetalRemoteHostUIView: UIView {
    override class var layerClass: AnyClass { CAMetalLayer.self }

    private var metalLayer: CAMetalLayer { layer as! CAMetalLayer }
    private let gestureController: RemoteGestureController

    var isInteractive = false {
        didSet {
            if oldValue && !isInteractive {
                clearAllLocalInputState()
            }
        }
    }
    var isViewOnly = false
    var isTyping = false
    var sourceSize = CGSize(width: 1920, height: 1080)

    var onSurfaceAttachedChanged: ((Bool) -> Void)?
    var onDrawableSizeChanged: ((CGSize) -> Void)?
    var onHardwarePointerStateChanged: ((Bool) -> Void)?
    var onHardwarePointerMove: ((Float, Float) -> Void)?
    var onHardwareMouseButton: ((Float, Float, UInt8, Bool) -> Void)?
    var onHardwareScroll: ((Float, Float, Float, Float) -> Void)?
    var onHardwareKey: ((String, Bool) -> Void)?
    var onOptionSpace: (() -> Void)?
    var onDoubleEscape: (() -> Void)?

    private var isAppForeground = true
    private var surfaceAttached = false
    private var lastAttachedPixelWidth: UInt32 = 0
    private var lastAttachedPixelHeight: UInt32 = 0
    private var lastAttachedScale: Float = 0

    // iPadOS external hardware pointer & keyboard state
    private var indirectButtonDown: UInt8?
    private var indirectLastNormalized = CGPoint(x: 0.5, y: 0.5)
    private var didHandleSecondaryInTouches = false
    private var heldHardwareKeys: Set<String> = []
    private var lastEscapeTimestamp: CFTimeInterval = 0

    override var canBecomeFirstResponder: Bool { !isTyping }

    init(gestureController: RemoteGestureController) {
        self.gestureController = gestureController
        super.init(frame: .zero)
        // Dark charcoal #0F131C full-screen remote stage backdrop
        backgroundColor = UIColor(
            red: CGFloat(0x0F) / 255.0,
            green: CGFloat(0x13) / 255.0,
            blue: CGFloat(0x1C) / 255.0,
            alpha: 1.0
        )
        isOpaque = true
        isMultipleTouchEnabled = true
        isUserInteractionEnabled = true
        metalLayer.pixelFormat = .bgra8Unorm
        metalLayer.framebufferOnly = true
        metalLayer.contentsScale = UIScreen.main.scale
        installHardwareRecognizers()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    private func installHardwareRecognizers() {
        let hover = UIHoverGestureRecognizer(target: self, action: #selector(handleHover(_:)))
        addGestureRecognizer(hover)

        let scrollPan = UIPanGestureRecognizer(target: self, action: #selector(handleHardwareScroll(_:)))
        scrollPan.allowedScrollTypesMask = .all
        scrollPan.allowedTouchTypes = []
        scrollPan.cancelsTouchesInView = false
        addGestureRecognizer(scrollPan)

        let secondaryTap = UITapGestureRecognizer(target: self, action: #selector(handleSecondaryTap(_:)))
        secondaryTap.buttonMaskRequired = .secondary
        secondaryTap.allowedTouchTypes = [NSNumber(value: UITouch.TouchType.indirectPointer.rawValue)]
        secondaryTap.cancelsTouchesInView = false
        addGestureRecognizer(secondaryTap)
    }

    // MARK: - Metal Surface Zero-Copy Lifecycle (`NoGpuSubmitAfterDetach`)

    func setMetalLayerPresentationVisible(_ visible: Bool) {
        // When single-frame PNG fallback renders beneath in SwiftUI, make background transparent
        // so the fallback UIImage shows cleanly while keeping this view as the unified input surface.
        if visible {
            backgroundColor = UIColor(
                red: CGFloat(0x0F) / 255.0,
                green: CGFloat(0x13) / 255.0,
                blue: CGFloat(0x1C) / 255.0,
                alpha: 1.0
            )
            isOpaque = true
        } else {
            backgroundColor = .clear
            isOpaque = false
        }
    }

    func syncForegroundAttachment(_ foreground: Bool) {
        isAppForeground = foreground
        if !foreground {
            detachSynchronouslyAndClearInput()
        } else if window != nil {
            attachOrResizeSurfaceIfReady()
        }
    }

    func detachSynchronouslyAndClearInput() {
        clearAllLocalInputState()
        if surfaceAttached {
            surfaceAttached = false
            lastAttachedPixelWidth = 0
            lastAttachedPixelHeight = 0
            lastAttachedScale = 0
            // Synchronous GPU drain before returning (`MobileLifecycle.tla::NoGpuSubmitAfterDetach`).
            UnbezelCoreBridge.shared.detachVideoSurface()
            onSurfaceAttachedChanged?(false)
        }
    }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        if window == nil {
            detachSynchronouslyAndClearInput()
        } else {
            attachOrResizeSurfaceIfReady()
            syncFirstResponderState()
        }
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        gestureController.viewSize = bounds.size
        onDrawableSizeChanged?(bounds.size)
        attachOrResizeSurfaceIfReady()
    }

    private func attachOrResizeSurfaceIfReady() {
        guard isAppForeground, window != nil else { return }
        let logicalSize = bounds.size
        guard logicalSize.width >= 2, logicalSize.height >= 2 else { return }

        let scale = max(window?.screen.scale ?? UIScreen.main.scale, 1.0)
        let pixelW = UInt32(max(round(logicalSize.width * scale), 1))
        let pixelH = UInt32(max(round(logicalSize.height * scale), 1))
        let scaleF = Float(scale)

        if !surfaceAttached {
            metalLayer.contentsScale = scale
            metalLayer.drawableSize = CGSize(width: CGFloat(pixelW), height: CGFloat(pixelH))
            let ptr = Unmanaged.passUnretained(metalLayer).toOpaque()
            let attached = UnbezelCoreBridge.shared.attachVideoSurface(
                metalLayerPtr: ptr,
                width: pixelW,
                height: pixelH,
                scale: scaleF
            )
            surfaceAttached = attached
            if attached {
                lastAttachedPixelWidth = pixelW
                lastAttachedPixelHeight = pixelH
                lastAttachedScale = scaleF
            }
            onSurfaceAttachedChanged?(attached)
        } else if pixelW != lastAttachedPixelWidth
            || pixelH != lastAttachedPixelHeight
            || abs(scaleF - lastAttachedScale) > 0.01 {
            metalLayer.contentsScale = scale
            metalLayer.drawableSize = CGSize(width: CGFloat(pixelW), height: CGFloat(pixelH))
            UnbezelCoreBridge.shared.resizeVideoSurface(width: pixelW, height: pixelH, scale: scaleF)
            lastAttachedPixelWidth = pixelW
            lastAttachedPixelHeight = pixelH
            lastAttachedScale = scaleF
        }
    }

    // MARK: - First Responder & Local Cleanup

    func syncFirstResponderState() {
        if isTyping || !isInteractive {
            if isFirstResponder {
                releaseAllHeldHardwareKeys()
                _ = resignFirstResponder()
            }
        } else if window != nil && isInteractive && !isFirstResponder {
            becomeFirstResponder()
        }
    }

    private func clearAllLocalInputState() {
        releaseAllHeldHardwareKeys()
        releaseIndirectButtonIfHeld()
        gestureController.touchesCancelled()
        didHandleSecondaryInTouches = false
        lastEscapeTimestamp = 0
        if isFirstResponder {
            _ = resignFirstResponder()
        }
    }

    override func resignFirstResponder() -> Bool {
        releaseAllHeldHardwareKeys()
        return super.resignFirstResponder()
    }

    private func hardwarePointToSourceNormalized(_ point: CGPoint) -> CGPoint {
        gestureController.viewSize = bounds.size
        gestureController.sourceSize = sourceSize
        return gestureController.screenPointToSourceUV(point).uv
    }

    // MARK: - iPadOS External Mouse / Trackpad Passthrough (Zero Double Cursor)

    @objc private func handleHover(_ recognizer: UIHoverGestureRecognizer) {
        guard isInteractive, !isViewOnly else { return }
        switch recognizer.state {
        case .began, .changed:
            onHardwarePointerStateChanged?(true)
            let pt = hardwarePointToSourceNormalized(recognizer.location(in: self))
            indirectLastNormalized = pt
            onHardwarePointerMove?(Float(pt.x), Float(pt.y))
        default:
            break
        }
    }

    @objc private func handleHardwareScroll(_ recognizer: UIPanGestureRecognizer) {
        guard isInteractive, !isViewOnly else { return }
        guard recognizer.state == .began || recognizer.state == .changed else { return }
        onHardwarePointerStateChanged?(true)
        let delta = recognizer.translation(in: self)
        recognizer.setTranslation(.zero, in: self)
        guard abs(delta.x) > 0.01 || abs(delta.y) > 0.01 else { return }
        let loc = hardwarePointToSourceNormalized(recognizer.location(in: self))
        indirectLastNormalized = loc
        onHardwareScroll?(Float(loc.x), Float(loc.y), Float(delta.x / 10.0), Float(delta.y / 10.0))
    }

    @objc private func handleSecondaryTap(_ recognizer: UITapGestureRecognizer) {
        guard isInteractive, !isViewOnly, recognizer.state == .ended else { return }
        if didHandleSecondaryInTouches {
            didHandleSecondaryInTouches = false
            return
        }
        onHardwarePointerStateChanged?(true)
        let loc = hardwarePointToSourceNormalized(recognizer.location(in: self))
        indirectLastNormalized = loc
        onHardwarePointerMove?(Float(loc.x), Float(loc.y))
        onHardwareMouseButton?(Float(loc.x), Float(loc.y), 1, true)
        onHardwareMouseButton?(Float(loc.x), Float(loc.y), 1, false)
    }

    // MARK: - Touch Routing (Indirect Pointer vs Direct Finger Gestures)

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        if !isTyping && isInteractive && !isFirstResponder {
            becomeFirstResponder()
        }
        var directAdded: [UITouch] = []
        for touch in touches {
            if touch.type == .indirectPointer {
                if isInteractive && !isViewOnly {
                    handleIndirectTouchBegan(touch, event: event)
                }
            } else {
                directAdded.append(touch)
            }
        }
        if !directAdded.isEmpty {
            gestureController.touchesBegan(directAdded, in: self)
        }
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        var directMoved: [UITouch] = []
        for touch in touches {
            if touch.type == .indirectPointer {
                if isInteractive && !isViewOnly {
                    handleIndirectTouchMoved(touch)
                }
            } else {
                directMoved.append(touch)
            }
        }
        if !directMoved.isEmpty {
            gestureController.touchesMoved(directMoved, in: self)
        }
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        var directEnded: [UITouch] = []
        for touch in touches {
            if touch.type == .indirectPointer {
                handleIndirectTouchEnded(touch)
            } else {
                directEnded.append(touch)
            }
        }
        if !directEnded.isEmpty {
            gestureController.touchesEnded(directEnded, in: self)
        }
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        var hasDirect = false
        for touch in touches {
            if touch.type == .indirectPointer {
                releaseIndirectButtonIfHeld()
            } else {
                hasDirect = true
            }
        }
        if hasDirect {
            gestureController.touchesCancelled()
        }
    }

    private func handleIndirectTouchBegan(_ touch: UITouch, event: UIEvent?) {
        onHardwarePointerStateChanged?(true)
        let pt = hardwarePointToSourceNormalized(touch.location(in: self))
        indirectLastNormalized = pt
        let mask = event?.buttonMask ?? .primary
        let button: UInt8 = mask.contains(.secondary) ? 1 : 0
        didHandleSecondaryInTouches = (button == 1)
        releaseIndirectButtonIfHeld()
        indirectButtonDown = button
        onHardwarePointerMove?(Float(pt.x), Float(pt.y))
        onHardwareMouseButton?(Float(pt.x), Float(pt.y), button, true)
    }

    private func handleIndirectTouchMoved(_ touch: UITouch) {
        let pt = hardwarePointToSourceNormalized(touch.location(in: self))
        indirectLastNormalized = pt
        onHardwarePointerMove?(Float(pt.x), Float(pt.y))
    }

    private func handleIndirectTouchEnded(_ touch: UITouch) {
        let pt = hardwarePointToSourceNormalized(touch.location(in: self))
        indirectLastNormalized = pt
        if let button = indirectButtonDown {
            indirectButtonDown = nil
            onHardwareMouseButton?(Float(pt.x), Float(pt.y), button, false)
        }
    }

    private func releaseIndirectButtonIfHeld() {
        if let button = indirectButtonDown {
            indirectButtonDown = nil
            onHardwareMouseButton?(Float(indirectLastNormalized.x), Float(indirectLastNormalized.y), button, false)
        }
    }

    // MARK: - iPadOS External Hardware Keyboard (`pressesBegan` / `Ended` / `Cancelled`)

    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        guard !isTyping else {
            super.pressesBegan(presses, with: event)
            return
        }
        var handled = false
        for press in presses {
            guard let key = press.key else { continue }

            // `Option + Space` opens or cycles the workspace switcher locally.
            if key.keyCode == .keyboardSpacebar
                && key.modifierFlags.contains(.alternate)
                && !key.modifierFlags.contains(.command)
                && !key.modifierFlags.contains(.control) {
                releaseAllHeldHardwareKeys()
                onOptionSpace?()
                handled = true
                continue
            }

            // `Esc × 2` within 400ms releases all input and exits the remote viewer.
            if key.keyCode == .keyboardEscape {
                let now = CACurrentMediaTime()
                if lastEscapeTimestamp > 0 && (now - lastEscapeTimestamp) <= 0.400 {
                    lastEscapeTimestamp = 0
                    releaseAllHeldHardwareKeys()
                    onDoubleEscape?()
                    handled = true
                    continue
                }
                lastEscapeTimestamp = now
            }

            guard isInteractive, !isViewOnly, let canonical = Self.canonicalKeyCode(for: key.keyCode) else {
                continue
            }
            heldHardwareKeys.insert(canonical)
            onHardwareKey?(canonical, true)
            handled = true
        }
        if !handled {
            super.pressesBegan(presses, with: event)
        }
    }

    override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        guard !isTyping else {
            super.pressesEnded(presses, with: event)
            return
        }
        var handled = false
        for press in presses {
            guard let key = press.key, let canonical = Self.canonicalKeyCode(for: key.keyCode) else { continue }
            if heldHardwareKeys.remove(canonical) != nil {
                onHardwareKey?(canonical, false)
                handled = true
            }
        }
        if !handled {
            super.pressesEnded(presses, with: event)
        }
    }

    override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        var handled = false
        for press in presses {
            guard let key = press.key, let canonical = Self.canonicalKeyCode(for: key.keyCode) else { continue }
            if heldHardwareKeys.remove(canonical) != nil {
                onHardwareKey?(canonical, false)
                handled = true
            }
        }
        if !handled {
            super.pressesCancelled(presses, with: event)
        }
    }

    private func releaseAllHeldHardwareKeys() {
        let keys = heldHardwareKeys
        heldHardwareKeys.removeAll()
        for code in keys {
            onHardwareKey?(code, false)
        }
    }

    /// Maps `UIKeyboardHIDUsage` directly to canonical `unbezel_proto::KeyCode` names.
    static func canonicalKeyCode(for usage: UIKeyboardHIDUsage) -> String? {
        switch usage {
        case .keyboardA: return "KeyA"
        case .keyboardB: return "KeyB"
        case .keyboardC: return "KeyC"
        case .keyboardD: return "KeyD"
        case .keyboardE: return "KeyE"
        case .keyboardF: return "KeyF"
        case .keyboardG: return "KeyG"
        case .keyboardH: return "KeyH"
        case .keyboardI: return "KeyI"
        case .keyboardJ: return "KeyJ"
        case .keyboardK: return "KeyK"
        case .keyboardL: return "KeyL"
        case .keyboardM: return "KeyM"
        case .keyboardN: return "KeyN"
        case .keyboardO: return "KeyO"
        case .keyboardP: return "KeyP"
        case .keyboardQ: return "KeyQ"
        case .keyboardR: return "KeyR"
        case .keyboardS: return "KeyS"
        case .keyboardT: return "KeyT"
        case .keyboardU: return "KeyU"
        case .keyboardV: return "KeyV"
        case .keyboardW: return "KeyW"
        case .keyboardX: return "KeyX"
        case .keyboardY: return "KeyY"
        case .keyboardZ: return "KeyZ"

        case .keyboard0, .keypad0: return "Digit0"
        case .keyboard1, .keypad1: return "Digit1"
        case .keyboard2, .keypad2: return "Digit2"
        case .keyboard3, .keypad3: return "Digit3"
        case .keyboard4, .keypad4: return "Digit4"
        case .keyboard5, .keypad5: return "Digit5"
        case .keyboard6, .keypad6: return "Digit6"
        case .keyboard7, .keypad7: return "Digit7"
        case .keyboard8, .keypad8: return "Digit8"
        case .keyboard9, .keypad9: return "Digit9"

        case .keyboardReturnOrEnter, .keypadEnter: return "Enter"
        case .keyboardEscape: return "Escape"
        case .keyboardDeleteOrBackspace: return "Backspace"
        case .keyboardTab: return "Tab"
        case .keyboardSpacebar: return "Space"
        case .keyboardHyphen, .keypadHyphen: return "Minus"
        case .keyboardEqualSign, .keypadEqualSign: return "Equal"
        case .keyboardOpenBracket: return "BracketLeft"
        case .keyboardCloseBracket: return "BracketRight"
        case .keyboardBackslash: return "Backslash"
        case .keyboardSemicolon: return "Semicolon"
        case .keyboardQuote: return "Quote"
        case .keyboardGraveAccentAndTilde: return "Grave"
        case .keyboardComma, .keypadComma: return "Comma"
        case .keyboardPeriod, .keypadPeriod: return "Period"
        case .keyboardSlash, .keypadSlash: return "Slash"
        case .keyboardDeleteForward: return "Delete"
        case .keyboardInsert: return "Insert"
        case .keyboardHome: return "Home"
        case .keyboardEnd: return "End"
        case .keyboardPageUp: return "PageUp"
        case .keyboardPageDown: return "PageDown"
        case .keyboardUpArrow: return "ArrowUp"
        case .keyboardDownArrow: return "ArrowDown"
        case .keyboardLeftArrow: return "ArrowLeft"
        case .keyboardRightArrow: return "ArrowRight"
        case .keyboardCapsLock: return "CapsLock"
        case .keyboardScrollLock: return "ScrollLock"

        case .keyboardLeftControl: return "ControlLeft"
        case .keyboardRightControl: return "ControlRight"
        case .keyboardLeftShift: return "ShiftLeft"
        case .keyboardRightShift: return "ShiftRight"
        case .keyboardLeftAlt: return "AltLeft"
        case .keyboardRightAlt: return "AltRight"
        case .keyboardLeftGUI: return "MetaLeft"
        case .keyboardRightGUI: return "MetaRight"

        case .keyboardF1: return "F1"
        case .keyboardF2: return "F2"
        case .keyboardF3: return "F3"
        case .keyboardF4: return "F4"
        case .keyboardF5: return "F5"
        case .keyboardF6: return "F6"
        case .keyboardF7: return "F7"
        case .keyboardF8: return "F8"
        case .keyboardF9: return "F9"
        case .keyboardF10: return "F10"
        case .keyboardF11: return "F11"
        case .keyboardF12: return "F12"

        default:
            return nil
        }
    }
}
