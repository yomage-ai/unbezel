import Foundation
import UIKit
import UnbezelCore

struct ExtractedOtp {
    let code: String
    let sender: String?
}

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

    func dispatchAction(_ action: [String: Any]) -> [String: Any] {
        guard let data = try? JSONSerialization.data(withJSONObject: action),
              let raw = String(data: data, encoding: .utf8) else { return ["ok": false, "error": "设备请求无效"] }
        return Self.parseJson(raw.withCString { consumeCString(unbezel_ios_dispatch_action($0)) })
    }

    func getSnapshotData() -> Data? {
        let raw = consumeCString(unbezel_ios_get_snapshot())
        return raw.data(using: .utf8)
    }

    func pushClipboard(_ text: String) {
        text.withCString { cText in
            unbezel_ios_push_clipboard(cText)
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
