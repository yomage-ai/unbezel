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

    func personal(_ request: [String: Any]) -> [String: Any] {
        guard let data = try? JSONSerialization.data(withJSONObject: request),
              let raw = String(data: data, encoding: .utf8) else { return ["error": "设备请求无效"] }
        return Self.parseJson(raw.withCString { consumeCString(unbezel_ios_personal($0)) })
    }

    func pushClipboard(_ text: String) {
        text.withCString { cText in
            unbezel_ios_push_clipboard(cText)
        }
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

    static func parseJson(_ raw: String) -> [String: Any] {
        guard let data = raw.data(using: .utf8),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else {
            return ["ok": false, "error": "invalid json from core"]
        }
        return obj
    }
}
