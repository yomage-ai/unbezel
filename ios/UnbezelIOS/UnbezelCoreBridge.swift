import Foundation
import UIKit
import UnbezelCore

/// Thin Swift-to-C-ABI bridge wrapping `UnbezelCore.xcframework` (`libunbezel_ios.a`).
final class UnbezelCoreBridge {
    static let shared = UnbezelCoreBridge()

    private var eventHandler: ((String) -> Void)?

    private init() {}

    func setEventHandler(_ handler: @escaping (String) -> Void) {
        self.eventHandler = handler
    }

    private static let rawCallback: UnbezelEventCallback = { cStr, _ in
        let jsonString = String(cString: cStr)
        DispatchQueue.main.async {
            UnbezelCoreBridge.shared.eventHandler?(jsonString)
        }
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

    func startListen(port: UInt16 = 0, side: String = "bottom", allowAgent: Bool) -> [String: Any] {
        let raw = side.withCString { cSide in
            consumeCString(unbezel_ios_start_listen(port, cSide, allowAgent))
        }
        return Self.parseJson(raw)
    }

    func connect(targetAddr: String, expectedID: String, fingerprint: String, attempt: Int64, allowAgent: Bool) -> [String: Any] {
        let raw = targetAddr.withCString { addr in
            expectedID.withCString { id in
                fingerprint.withCString { fp in
                    consumeCString(unbezel_ios_connect_verified(addr, "bottom", allowAgent, id, fp, attempt))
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

    func checkConnection() { unbezel_ios_check_connection() }

    func stop() {
        unbezel_ios_stop()
    }

    func pushClipboard(_ text: String) {
        text.withCString { cText in
            unbezel_ios_push_clipboard(cText)
        }
    }

    func requestRemotePaste() {
        unbezel_ios_request_remote_paste()
    }

    func sendFile(path: String) -> [String: Any] {
        let raw = path.withCString { cPath in
            consumeCString(unbezel_ios_send_file(cPath))
        }
        return Self.parseJson(raw)
    }

    func mobileTable(_ request: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: request) else { return }
        String(decoding: data, as: UTF8.self).withCString { unbezel_ios_mobile_table($0) }
    }

    func takeShelfItem(payloadId: UInt64) {
        unbezel_ios_take_shelf_item(payloadId)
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

    func requestRemoteScreenshot(maxWidth: UInt32 = 1280) -> [String: Any] {
        let raw = consumeCString(unbezel_ios_request_remote_screenshot(maxWidth))
        return Self.parseJson(raw)
    }

    func remoteMove(x: Float, y: Float) -> [String: Any] {
        let raw = consumeCString(unbezel_ios_remote_move(x, y))
        return Self.parseJson(raw)
    }

    func remoteClick(x: Float, y: Float, button: UInt8 = 0, count: UInt8 = 1) -> [String: Any] {
        let raw = consumeCString(unbezel_ios_remote_click(x, y, button, count))
        return Self.parseJson(raw)
    }

    func remoteScroll(dx: Float, dy: Float) -> [String: Any] {
        let raw = consumeCString(unbezel_ios_remote_scroll(dx, dy))
        return Self.parseJson(raw)
    }

    func remoteTypeText(_ text: String) -> [String: Any] {
        let raw = text.withCString { cText in
            consumeCString(unbezel_ios_remote_type_text(cText))
        }
        return Self.parseJson(raw)
    }

    func detectLanIp() -> String? {
        let raw = consumeCString(unbezel_ios_detect_lan_ip())
        return Self.parseJson(raw)["ip"] as? String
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
