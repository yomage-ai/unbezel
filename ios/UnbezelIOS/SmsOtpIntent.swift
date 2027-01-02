import AppIntents
import Foundation
import UIKit
import UniformTypeIdentifiers

private actor OtpDedupGate {
    static let shared = OtpDedupGate()
    private var recentCodes: [String: Date] = [:]
    private let windowSeconds: TimeInterval = 10.0
    private let maxEntries = 32

    func shouldProcess(_ code: String) -> Bool {
        let now = Date()
        recentCodes = recentCodes.filter { now.timeIntervalSince($0.value) < windowSeconds }
        if let prev = recentCodes[code], now.timeIntervalSince(prev) < windowSeconds {
            return false
        }
        if recentCodes.count >= maxEntries,
           let oldestKey = recentCodes.min(by: { $0.value < $1.value })?.key {
            recentCodes.removeValue(forKey: oldestKey)
        }
        recentCodes[code] = now
        return true
    }
}

@available(iOS 16.0, *)
struct SyncSmsCodeIntent: AppIntent {
    static var title: LocalizedStringResource = "同步短信验证码"
    static var description = IntentDescription(
        "从短信正文提取验证码，自动复制到本机并加密同步到局域网内在线的「我的设备」。",
        categoryName: "剪贴板",
        searchKeywords: ["验证码", "短信", "OTP", "SMS", "剪贴板", "Unbezel"]
    )
    static var openAppWhenRun: Bool = false

    @Parameter(
        title: "短信内容",
        description: "自动接收快捷指令自动化传入的短信正文。",
        requestValueDialog: IntentDialog("请粘贴包含验证码的短信正文"),
        inputConnectionBehavior: .connectToPreviousIntentResult
    )
    var message: String

    static var parameterSummary: some ParameterSummary {
        Summary("从 \(\.$message) 同步短信验证码")
    }

    func perform() async throws -> some IntentResult & ProvidesDialog {
        let trimmed = message.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            return .result(dialog: "未收到短信内容，请在自动化中确认参数已设为「快捷指令输入」")
        }
        guard let otp = UnbezelCoreBridge.shared.extractOtp(trimmed) else {
            return .result(dialog: "未在内容中识别到验证码")
        }
        guard await OtpDedupGate.shared.shouldProcess(otp.code) else {
            return .result(dialog: "该验证码刚刚已同步")
        }

        // Best-effort local sensitive copy via shared coordinator so an active app never
        // re-broadcasts the OTP as an ordinary non-sensitive clipboard offer.
        await MainActor.run {
            PasteboardCoordinator.shared.writeLocal(text: otp.code, sensitive: true)
        }

        let identity = await MainActor.run { UnbezelStore.resolvedDeviceIdentity() }

        // 1. Fast path: verified live delivery + cached LAN peer addresses for unresolved members.
        let first = await Task.detached(priority: .userInitiated) {
            UnbezelCoreBridge.shared.pushOtpOneshot(
                inboxDir: identity.inboxDir,
                deviceId: identity.deviceId,
                deviceName: identity.deviceName,
                code: otp.code,
                sender: otp.sender,
                nearby: [],
                excludeFps: [],
                timeoutMs: 3000
            )
        }.value

        var sent = first.sent
        let resolvedFps = first.confirmedFps

        // 2. Fallback path: if any eligible members remain unresolved (e.g. stale suspended link
        // or restarted Mac on a new port/IP), run a short Bonjour scan and dial only remaining peers.
        if !first.blocked && first.remaining > 0 {
            let discovered = await unbezelQuickBonjourScan(localDeviceId: identity.deviceId)
            if !discovered.isEmpty {
                let second = await Task.detached(priority: .userInitiated) {
                    UnbezelCoreBridge.shared.pushOtpOneshot(
                        inboxDir: identity.inboxDir,
                        deviceId: identity.deviceId,
                        deviceName: identity.deviceName,
                        code: otp.code,
                        sender: otp.sender,
                        nearby: discovered,
                        excludeFps: resolvedFps,
                        timeoutMs: 4000
                    )
                }.value
                sent += second.sent
            }
        }

        let formatter = DateFormatter()
        formatter.dateFormat = "HH:mm"
        let timeStr = formatter.string(from: Date())
        // Never persist SMS-derived labels or OTP digits to UserDefaults.
        let summary = sent > 0
            ? "最近同步：\(timeStr)（已送到 \(sent) 台设备）"
            : "最近识别：\(timeStr)（局域网暂无在线设备）"
        UserDefaults.standard.set(summary, forKey: UnbezelStore.lastOtpSyncSummaryKey)

        if sent > 0 {
            return .result(dialog: "已自动复制并同步验证码到 \(sent) 台设备")
        }
        return .result(dialog: "已提取验证码，但局域网内暂无在线设备")
    }
}

func unbezelQuickBonjourScan(
    localDeviceId: String,
    durationNs: UInt64 = 1_400_000_000
) async -> [(code: String, addr: String)] {
    let state = await MainActor.run { () -> (BonjourDiscovery, BoxedPeers) in
        let box = BoxedPeers()
        let discovery = BonjourDiscovery()
        discovery.onPeersChanged = { peers in
            box.peers = peers
                .filter { $0.supportsTables && !$0.fingerprint.isEmpty && $0.fingerprint.uppercased() != "UNKNOWN" }
                .map { (code: $0.fingerprint, addr: $0.addr) }
        }
        discovery.startBrowsing(localDeviceId: localDeviceId)
        return (discovery, box)
    }
    try? await Task.sleep(nanoseconds: durationNs)
    return await MainActor.run {
        state.0.stopBrowsing()
        return state.1.peers
    }
}

private final class BoxedPeers: @unchecked Sendable {
    var peers: [(code: String, addr: String)] = []
}

/// Shared deep-link / AppIntent handoff bridge supporting both warm-start and cold-start launches
/// from Siri, Shortcuts, Control Center, and Lock Screen widgets directly into a Personal Space desktop.
@MainActor
final class RemoteDesktopDeepLinkBridge {
    static let shared = RemoteDesktopDeepLinkBridge()
    static let pendingTargetNotification = Notification.Name("com.unbezel.ios.openRemoteDesktopTarget")
    private static let pendingTargetDefaultsKey = "unbezel.ios.pending_remote_target_query"
    private static let pendingTimestampDefaultsKey = "unbezel.ios.pending_remote_target_ts"

    private init() {}

    func requestOpen(targetQuery: String?) {
        let cleaned = targetQuery?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let payload = cleaned.isEmpty ? "__auto__" : cleaned
        UserDefaults.standard.set(payload, forKey: Self.pendingTargetDefaultsKey)
        UserDefaults.standard.set(Date().timeIntervalSince1970, forKey: Self.pendingTimestampDefaultsKey)
        NotificationCenter.default.post(
            name: Self.pendingTargetNotification,
            object: nil,
            userInfo: ["target": payload]
        )
    }

    func consumePendingTargetQuery() -> String? {
        guard let raw = UserDefaults.standard.string(forKey: Self.pendingTargetDefaultsKey) else {
            return nil
        }
        let ts = UserDefaults.standard.double(forKey: Self.pendingTimestampDefaultsKey)
        UserDefaults.standard.removeObject(forKey: Self.pendingTargetDefaultsKey)
        UserDefaults.standard.removeObject(forKey: Self.pendingTimestampDefaultsKey)
        // Ignore stale requests older than 30 seconds (e.g. aborted launch).
        if ts > 0 && Date().timeIntervalSince1970 - ts > 30 {
            return nil
        }
        return raw
    }
}

@available(iOS 16.0, *)
struct OpenRemoteDesktopIntent: AppIntent {
    static var title: LocalizedStringResource = "打开远控桌面"
    static var description = IntentDescription(
        "一键直达个人空间中的指定电脑远程桌面（支持按需跨网接通与息屏唤醒）。",
        categoryName: "远程控制",
        searchKeywords: ["远控", "桌面", "电脑", "控制", "Remote", "Desktop", "Unbezel"]
    )
    static var openAppWhenRun: Bool = true

    @Parameter(
        title: "电脑名称或配对码",
        description: "留空时自动连接个人空间中最近或第一台可达桌面。",
        requestValueDialog: IntentDialog("要打开哪台电脑的远程桌面？")
    )
    var targetDevice: String?

    static var parameterSummary: some ParameterSummary {
        Summary("打开 \(\.$targetDevice) 的远程桌面")
    }

    func perform() async throws -> some IntentResult & ProvidesDialog {
        let query = targetDevice?.trimmingCharacters(in: .whitespacesAndNewlines)
        await MainActor.run {
            RemoteDesktopDeepLinkBridge.shared.requestOpen(targetQuery: query)
        }
        if let query, !query.isEmpty {
            return .result(dialog: "正在打开「\(query)」的远程桌面")
        }
        return .result(dialog: "正在打开个人空间远程桌面")
    }
}

@available(iOS 16.0, *)
struct UnbezelAppShortcuts: AppShortcutsProvider {
    static var shortcutTileColor: ShortcutTileColor = .blue

    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: OpenRemoteDesktopIntent(),
            phrases: [
                "用 \(.applicationName) 打开远控桌面",
                "用 \(.applicationName) 远控电脑",
                "使用 \(.applicationName) 连接我的电脑",
            ],
            shortTitle: "打开远控桌面",
            systemImageName: "display"
        )
        AppShortcut(
            intent: FetchDesktopClipboardIntent(),
            phrases: [
                "用 \(.applicationName) 获取电脑剪贴板",
                "用 \(.applicationName) 获取电脑截图",
                "用 \(.applicationName) 拉取桌面剪贴板",
            ],
            shortTitle: "获取电脑剪贴板",
            systemImageName: "doc.on.clipboard"
        )
        AppShortcut(
            intent: SyncSmsCodeIntent(),
            phrases: [
                "用 \(.applicationName) 同步短信验证码",
                "使用 \(.applicationName) 同步验证码",
            ],
            shortTitle: "同步短信验证码",
            systemImageName: "key.radiowaves.forward"
        )
    }
}
