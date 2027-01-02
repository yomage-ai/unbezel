import CoreGraphics
import Foundation
import UIKit
import UnbezelCore

struct ExtractedOtp {
    let code: String
    let sender: String?
}

struct UspFrameMeta: Sendable {
    let sessionId: UInt64
    let frameId: UInt32
    let width: UInt32
    let height: UInt32
    let logicalWidth: UInt32
    let logicalHeight: UInt32
}

struct DecodedUspFrame: @unchecked Sendable {
    let seq: Int64
    let sessionId: UInt64
    let frameId: UInt32
    let width: UInt32
    let height: UInt32
    let logicalWidth: UInt32
    let logicalHeight: UInt32
    let image: UIImage
}

struct RemoteCursorMeta: Sendable {
    let x: Float
    let y: Float
    let visible: Bool
    let shapeId: UInt64
}

/// Thin Swift-to-C-ABI bridge wrapping `UnbezelCore.xcframework` (`libunbezel_ios.a`).
final class UnbezelCoreBridge {
    static let shared = UnbezelCoreBridge()

    private static let maxUspFrameBytes = 64 * 1024 * 1024
    private static let srgbColorSpace: CGColorSpace =
        CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB()

    private var eventHandler: ((String) -> Void)?
    private let frameHandlerLock = NSLock()
    private var frameHandler: ((UspFrameMeta) -> Void)?

    private init() {}

    func setEventHandler(_ handler: @escaping (String) -> Void) {
        self.eventHandler = handler
    }

    func setFrameHandler(_ handler: ((UspFrameMeta) -> Void)?) {
        frameHandlerLock.lock()
        self.frameHandler = handler
        frameHandlerLock.unlock()
        unbezel_ios_set_frame_callback(handler != nil ? Self.rawFrameCallback : nil, nil)
    }

    private func dispatchFrameReady(_ meta: UspFrameMeta) {
        frameHandlerLock.lock()
        let handler = self.frameHandler
        frameHandlerLock.unlock()
        handler?(meta)
    }

    private static let rawCallback: UnbezelEventCallback = { cStr, _ in
        let jsonString = String(cString: cStr)
        DispatchQueue.main.async {
            UnbezelCoreBridge.shared.eventHandler?(jsonString)
        }
    }

    private static let rawFrameCallback: UnbezelFrameCallback = {
        sessionId, frameId, width, height, logicalWidth, logicalHeight, _ in
        let meta = UspFrameMeta(
            sessionId: sessionId,
            frameId: frameId,
            width: width,
            height: height,
            logicalWidth: logicalWidth,
            logicalHeight: logicalHeight
        )
        UnbezelCoreBridge.shared.dispatchFrameReady(meta)
    }

    private func consumeCString(_ ptr: UnsafeMutablePointer<CChar>) -> String {
        defer { unbezel_ios_free_string(ptr) }
        return String(cString: ptr)
    }

    func initialize(
        deviceId: String,
        deviceName: String,
        widthPx: UInt32,
        heightPx: UInt32,
        physWMm: Float,
        physHMm: Float,
        scaleFactor: Float,
        role: String,
        inboxDir: String
    ) -> [String: Any] {
        let raw = deviceId.withCString { cId in
            deviceName.withCString { cName in
                role.withCString { cRole in
                    inboxDir.withCString { cInbox in
                        consumeCString(
                            unbezel_ios_init(
                                cId,
                                cName,
                                widthPx,
                                heightPx,
                                physWMm,
                                physHMm,
                                scaleFactor,
                                cRole,
                                cInbox,
                                Self.rawCallback,
                                nil
                            )
                        )
                    }
                }
            }
        }
        return Self.parseJson(raw)
    }

    func personal(_ request: [String: Any]) -> [String: Any] {
        guard let data = try? JSONSerialization.data(withJSONObject: request),
              let raw = String(data: data, encoding: .utf8) else { return ["error": "设备请求无效"] }
        return Self.parseJson(raw.withCString { consumeCString(unbezel_ios_personal($0)) })
    }

    func dispatchAction(_ action: [String: Any]) -> [String: Any] {
        guard let data = try? JSONSerialization.data(withJSONObject: action),
              let raw = String(data: data, encoding: .utf8) else { return ["ok": false, "error": "设备请求无效"] }
        return Self.parseJson(raw.withCString { consumeCString(unbezel_ios_dispatch_action($0)) })
    }

    func getSnapshotData() -> Data? {
        let raw = consumeCString(unbezel_ios_get_snapshot())
        return raw.data(using: .utf8)
    }

    @discardableResult
    func pushClipboard(_ text: String, manual: Bool = false) -> Bool {
        text.withCString { cText in
            unbezel_ios_push_clipboard(cText, manual)
        }
    }

    func extractOtp(_ text: String) -> ExtractedOtp? {
        let raw = text.withCString { cText in
            consumeCString(unbezel_ios_extract_otp(cText))
        }
        let obj = Self.parseJson(raw)
        guard (obj["found"] as? Bool) == true,
              let code = obj["code"] as? String, !code.isEmpty else {
            return nil
        }
        let sender = (obj["sender"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        return ExtractedOtp(code: code, sender: sender?.isEmpty == false ? sender : nil)
    }

    func pushOtp(code: String, sender: String?) -> Int {
        let senderStr = sender ?? ""
        let raw = code.withCString { cCode in
            senderStr.withCString { cSender in
                consumeCString(unbezel_ios_push_otp(cCode, cSender))
            }
        }
        let obj = Self.parseJson(raw)
        return (obj["sent"] as? NSNumber)?.intValue ?? 0
    }

    @discardableResult
    func publishDeviceNotification(
        notificationId: String,
        appId: String,
        appName: String,
        unreadCount: UInt32 = 0,
        timestampMs: UInt64 = 0
    ) -> Bool {
        let raw = notificationId.withCString { cId in
            appId.withCString { cAppId in
                appName.withCString { cAppName in
                    consumeCString(
                        unbezel_ios_publish_device_notification(
                            cId,
                            cAppId,
                            cAppName,
                            unreadCount,
                            timestampMs
                        )
                    )
                }
            }
        }
        return (Self.parseJson(raw)["ok"] as? Bool) == true
    }

    @discardableResult
    func dismissDeviceNotification(
        notificationId: String?,
        appId: String?,
        timestampMs: UInt64 = 0
    ) -> Bool {
        let nid = notificationId ?? ""
        let aid = appId ?? ""
        let raw = nid.withCString { cId in
            aid.withCString { cAppId in
                consumeCString(
                    unbezel_ios_dismiss_device_notification(
                        nid.isEmpty ? nil : cId,
                        aid.isEmpty ? nil : cAppId,
                        timestampMs
                    )
                )
            }
        }
        return (Self.parseJson(raw)["ok"] as? Bool) == true
    }

    struct OtpPushOutcome: Sendable {
        let sent: Int
        let confirmedFps: [String]
        let remaining: Int
        let blocked: Bool
    }

    func pushOtpOneshot(
        inboxDir: String,
        deviceId: String,
        deviceName: String,
        code: String,
        sender: String?,
        nearby: [(code: String, addr: String)],
        excludeFps: [String] = [],
        timeoutMs: UInt32 = 5500
    ) -> OtpPushOutcome {
        let senderStr = sender ?? ""
        let nearbyList = nearby.map { ["code": $0.code, "addr": $0.addr] }
        let nearbyJson: String
        if let data = try? JSONSerialization.data(withJSONObject: nearbyList),
           let str = String(data: data, encoding: .utf8) {
            nearbyJson = str
        } else {
            nearbyJson = "[]"
        }
        let excludeJson: String
        if let data = try? JSONSerialization.data(withJSONObject: excludeFps),
           let str = String(data: data, encoding: .utf8) {
            excludeJson = str
        } else {
            excludeJson = "[]"
        }
        let raw = inboxDir.withCString { cInbox in
            deviceId.withCString { cId in
                deviceName.withCString { cName in
                    code.withCString { cCode in
                        senderStr.withCString { cSender in
                            nearbyJson.withCString { cNearby in
                                excludeJson.withCString { cExclude in
                                    consumeCString(
                                        unbezel_ios_push_otp_oneshot(
                                            cInbox,
                                            cId,
                                            cName,
                                            cCode,
                                            cSender,
                                            cNearby,
                                            cExclude,
                                            timeoutMs
                                        )
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }
        let obj = Self.parseJson(raw)
        let ok = (obj["ok"] as? Bool) ?? false
        let sent = (obj["sent"] as? NSNumber)?.intValue ?? 0
        let confirmedFps = (obj["confirmed_fps"] as? [String]) ?? []
        let blocked = (obj["blocked"] as? Bool) ?? false
        let remaining: Int
        if ok, let rem = (obj["remaining"] as? NSNumber)?.intValue {
            remaining = rem
        } else {
            // Treat transport/actor errors or missing counts as unresolved so Bonjour fallback runs
            // unless the authoritative space explicitly reported a blocked state.
            remaining = blocked ? 0 : 1
        }
        return OtpPushOutcome(sent: sent, confirmedFps: confirmedFps, remaining: remaining, blocked: blocked)
    }

    struct DesktopClipboardFetchOutcome: Sendable {
        let ok: Bool
        let status: String
        let kind: String?
        let mimeType: String?
        let filePath: String?
        let text: String?
        let byteLen: UInt64
        let digest: String?
        let sourceFp: String?
        let sourceName: String?
        let ageMs: UInt64?
        let observedUptimeMs: Double
        let respondedFps: [String]
        let liveFps: [String]
        let remaining: Int
        let blocked: Bool
        let mode: String
        let error: String?
    }

    func fetchDesktopClipboardOneshot(
        inboxDir: String,
        outputDir: String,
        deviceId: String,
        deviceName: String,
        preference: String = "auto",
        knownDigests: [String: String] = [:],
        targetQuery: String? = nil,
        nearby: [(code: String, addr: String)] = [],
        excludeFps: [String] = [],
        maxBytes: UInt64 = 16 * 1024 * 1024,
        timeoutMs: UInt32 = 3000
    ) -> DesktopClipboardFetchOutcome {
        let knownJson: String
        if !knownDigests.isEmpty,
           let data = try? JSONSerialization.data(withJSONObject: knownDigests),
           let str = String(data: data, encoding: .utf8) {
            knownJson = str
        } else {
            knownJson = "{}"
        }
        let nearbyList = nearby.map { ["code": $0.code, "addr": $0.addr] }
        let nearbyJson: String
        if !nearbyList.isEmpty,
           let data = try? JSONSerialization.data(withJSONObject: nearbyList),
           let str = String(data: data, encoding: .utf8) {
            nearbyJson = str
        } else {
            nearbyJson = "[]"
        }
        let excludeJson: String
        if !excludeFps.isEmpty,
           let data = try? JSONSerialization.data(withJSONObject: excludeFps),
           let str = String(data: data, encoding: .utf8) {
            excludeJson = str
        } else {
            excludeJson = "[]"
        }
        let targetStr = targetQuery ?? ""
        let raw = inboxDir.withCString { cInbox in
            outputDir.withCString { cOut in
                deviceId.withCString { cId in
                    deviceName.withCString { cName in
                        preference.withCString { cPref in
                            knownJson.withCString { cKnown in
                                targetStr.withCString { cTarget in
                                    nearbyJson.withCString { cNearby in
                                        excludeJson.withCString { cExclude in
                                            consumeCString(
                                                unbezel_ios_fetch_desktop_clipboard_oneshot(
                                                    cInbox,
                                                    cOut,
                                                    cId,
                                                    cName,
                                                    cPref,
                                                    cKnown,
                                                    targetStr.isEmpty ? nil : cTarget,
                                                    cNearby,
                                                    cExclude,
                                                    maxBytes,
                                                    timeoutMs
                                                )
                                            )
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let observedUptimeMs = ProcessInfo.processInfo.systemUptime * 1000.0
        let obj = Self.parseJson(raw)
        let ok = (obj["ok"] as? Bool) ?? false
        let status = (obj["status"] as? String) ?? (ok ? "offline" : "error")
        let blocked = (obj["blocked"] as? Bool) ?? (status == "blocked")
        let respondedFps = (obj["responded_fps"] as? [String]) ?? []
        let liveFps = (obj["live_fps"] as? [String]) ?? []
        let remaining: Int
        if ok, let rem = (obj["remaining"] as? NSNumber)?.intValue {
            remaining = rem
        } else {
            remaining = blocked ? 0 : 1
        }
        return DesktopClipboardFetchOutcome(
            ok: ok,
            status: status,
            kind: obj["kind"] as? String,
            mimeType: obj["mime_type"] as? String,
            filePath: obj["file_path"] as? String,
            text: obj["text"] as? String,
            byteLen: (obj["byte_len"] as? NSNumber)?.uint64Value ?? 0,
            digest: obj["digest"] as? String,
            sourceFp: obj["source_fp"] as? String,
            sourceName: obj["source_name"] as? String,
            ageMs: (obj["age_ms"] as? NSNumber)?.uint64Value,
            observedUptimeMs: observedUptimeMs,
            respondedFps: respondedFps,
            liveFps: liveFps,
            remaining: remaining,
            blocked: blocked,
            mode: (obj["mode"] as? String) ?? "oneshot",
            error: obj["error"] as? String
        )
    }

    func setAllowAgent(_ allow: Bool) {
        unbezel_ios_set_allow_agent(allow)
    }

    func completeScreenshot(
        requestId: UInt64,
        pngData: Data?,
        width: UInt32,
        height: UInt32,
        error: String?
    ) {
        if let err = error, !err.isEmpty {
            err.withCString { cErr in
                unbezel_ios_complete_screenshot(requestId, nil, 0, 0, 0, cErr)
            }
            return
        }
        guard let data = pngData, !data.isEmpty else {
            "empty PNG capture".withCString { cErr in
                unbezel_ios_complete_screenshot(requestId, nil, 0, 0, 0, cErr)
            }
            return
        }
        data.withUnsafeBytes { rawBuf in
            let ptr = rawBuf.bindMemory(to: UInt8.self).baseAddress
            unbezel_ios_complete_screenshot(requestId, ptr, data.count, width, height, nil)
        }
    }

    func detectLanIp() -> String? {
        let raw = consumeCString(unbezel_ios_detect_lan_ip())
        return Self.parseJson(raw)["ip"] as? String
    }

    /// Pulls and decodes the latest binary opaque RGBA8 USP frame off the main thread using a
    /// reusable `Data` backing buffer (zero JSON serialization).
    func copyLatestFrame(into reusableBuffer: inout Data, lastSeq: Int64) -> DecodedUspFrame? {
        var sessionId: UInt64 = 0
        var frameId: UInt32 = 0
        var width: UInt32 = 0
        var height: UInt32 = 0
        var logicalWidth: UInt32 = 0
        var logicalHeight: UInt32 = 0
        var byteLen: Int = 0

        func attemptCopy(buffer: inout Data) -> Int64 {
            let capacity = buffer.count
            if capacity == 0 {
                return unbezel_ios_copy_latest_frame(
                    nil,
                    0,
                    &sessionId,
                    &frameId,
                    &width,
                    &height,
                    &logicalWidth,
                    &logicalHeight,
                    &byteLen
                )
            }
            return buffer.withUnsafeMutableBytes { rawBuf in
                let ptr = rawBuf.bindMemory(to: UInt8.self).baseAddress
                return unbezel_ios_copy_latest_frame(
                    ptr,
                    capacity,
                    &sessionId,
                    &frameId,
                    &width,
                    &height,
                    &logicalWidth,
                    &logicalHeight,
                    &byteLen
                )
            }
        }

        var seq = attemptCopy(buffer: &reusableBuffer)
        if seq == -1 && byteLen > 0 {
            guard byteLen <= Self.maxUspFrameBytes else { return nil }
            reusableBuffer = Data(count: byteLen)
            seq = attemptCopy(buffer: &reusableBuffer)
        }

        guard seq > 0, seq != lastSeq else { return nil }
        let w = Int(width)
        let h = Int(height)
        guard w > 0, h > 0 else { return nil }
        let (expectedBytes, overflow) = w.multipliedReportingOverflow(by: h * 4)
        guard !overflow, expectedBytes > 0, byteLen >= expectedBytes, reusableBuffer.count >= expectedBytes else {
            return nil
        }

        // Preserve exact frame byte count when dimensions shrink so `CFData` starts at offset 0.
        let pixelData: Data = reusableBuffer.count == expectedBytes
            ? reusableBuffer
            : Data(reusableBuffer.prefix(expectedBytes))

        guard let provider = CGDataProvider(data: pixelData as CFData) else { return nil }
        let bitmapInfo = CGBitmapInfo(
            rawValue: CGImageAlphaInfo.noneSkipLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue
        )
        guard let cgImage = CGImage(
            width: w,
            height: h,
            bitsPerComponent: 8,
            bitsPerPixel: 32,
            bytesPerRow: w * 4,
            space: Self.srgbColorSpace,
            bitmapInfo: bitmapInfo,
            provider: provider,
            decode: nil,
            shouldInterpolate: true,
            intent: .defaultIntent
        ) else {
            return nil
        }

        let image = UIImage(cgImage: cgImage, scale: 1.0, orientation: .up)
        return DecodedUspFrame(
            seq: seq,
            sessionId: sessionId,
            frameId: frameId,
            width: width,
            height: height,
            logicalWidth: logicalWidth > 0 ? logicalWidth : width,
            logicalHeight: logicalHeight > 0 ? logicalHeight : height,
            image: image
        )
    }

    // MARK: - Hot-Path Remote Input (Zero JSON)

    func setRemoteControl(route: String?, keyboardCapture: Bool) {
        if let route, !route.isEmpty {
            route.withCString { cRoute in
                unbezel_ios_set_remote_control(cRoute, keyboardCapture)
            }
        } else {
            unbezel_ios_set_remote_control(nil, false)
        }
    }

    func pointerMove(route: String, x: Float, y: Float) {
        guard !route.isEmpty else { return }
        route.withCString { cRoute in
            unbezel_ios_pointer_move(cRoute, x, y)
        }
    }

    func mouseButton(route: String, x: Float, y: Float, button: UInt8, down: Bool) {
        guard !route.isEmpty else { return }
        route.withCString { cRoute in
            unbezel_ios_mouse_button(cRoute, x, y, button, down)
        }
    }

    func scroll(route: String, x: Float, y: Float, dx: Float, dy: Float) {
        guard !route.isEmpty else { return }
        route.withCString { cRoute in
            unbezel_ios_scroll(cRoute, x, y, dx, dy)
        }
    }

    func key(route: String, code: String, down: Bool) {
        guard !route.isEmpty, !code.isEmpty else { return }
        route.withCString { cRoute in
            code.withCString { cCode in
                unbezel_ios_key(cRoute, cCode, down)
            }
        }
    }

    func hotkey(route: String, modifiersCsv: String?, key: String) {
        guard !route.isEmpty, !key.isEmpty else { return }
        route.withCString { cRoute in
            key.withCString { cKey in
                if let modifiersCsv, !modifiersCsv.isEmpty {
                    modifiersCsv.withCString { cMods in
                        unbezel_ios_hotkey(cRoute, cMods, cKey)
                    }
                } else {
                    unbezel_ios_hotkey(cRoute, nil, cKey)
                }
            }
        }
    }

    func releaseAllInput() {
        unbezel_ios_release_all_input()
    }

    // MARK: - Zero-Copy Metal Surface, VSync, Token Input & Cursor Metadata

    @discardableResult
    func attachVideoSurface(
        metalLayerPtr: UnsafeMutableRawPointer?,
        width: UInt32,
        height: UInt32,
        scale: Float
    ) -> Bool {
        unbezel_ios_attach_video_surface(metalLayerPtr, width, height, scale)
    }

    func resizeVideoSurface(width: UInt32, height: UInt32, scale: Float) {
        unbezel_ios_resize_video_surface(width, height, scale)
    }

    func detachVideoSurface() {
        unbezel_ios_detach_video_surface()
    }

    func setViewportTransform(
        zoom: Float,
        panX: Float,
        panY: Float,
        magnifierActive: Bool,
        magnifierX: Float,
        magnifierY: Float,
        magnifierZoom: Float
    ) {
        unbezel_ios_set_viewport_transform(
            zoom,
            panX,
            panY,
            magnifierActive,
            magnifierX,
            magnifierY,
            magnifierZoom
        )
    }

    func reportVblank(deltaUs: UInt64, periodUs: UInt64) {
        unbezel_ios_report_vblank(deltaUs, periodUs)
    }

    func setRelativeLock(routeToken: UInt64, locked: Bool) {
        unbezel_ios_set_relative_lock(routeToken, locked)
    }

    func pointerDelta(routeToken: UInt64, dx: Float, dy: Float) {
        unbezel_ios_pointer_delta(routeToken, dx, dy)
    }

    func relativeMouseButton(routeToken: UInt64, button: UInt8, down: Bool) {
        unbezel_ios_relative_mouse_button(routeToken, button, down)
    }

    func relativeScroll(routeToken: UInt64, dx: Float, dy: Float) {
        unbezel_ios_relative_scroll(routeToken, dx, dy)
    }

    func inputText(_ text: String) {
        guard !text.isEmpty else { return }
        text.withCString { cText in
            unbezel_ios_input_text(cText)
        }
    }

    func latestCursor() -> RemoteCursorMeta? {
        var x: Float = 0
        var y: Float = 0
        var visible = false
        var shapeId: UInt64 = 0
        guard unbezel_ios_latest_cursor(&x, &y, &visible, &shapeId) else {
            return nil
        }
        return RemoteCursorMeta(x: x, y: y, visible: visible, shapeId: shapeId)
    }

    static func parseJson(_ raw: String) -> [String: Any] {
        guard let data = raw.data(using: .utf8),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else {
            return ["ok": false, "error": "invalid json from core"]
        }
        return obj
    }
}
