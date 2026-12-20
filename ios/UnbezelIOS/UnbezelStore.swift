import Foundation
import UIKit
import UniformTypeIdentifiers

struct ShelfParkedItem: Identifiable, Equatable {
    let payloadId: UInt64
    let source: String
    let summary: String
    let totalBytes: UInt64

    var id: UInt64 { payloadId }
}

struct ReceivedShelfFile: Identifiable, Equatable {
    let id = UUID()
    let relativePath: String
    let savedPath: String
    let bytes: UInt64
    let blake3Prefix: String
    let receivedAt: Date

    var fileURL: URL { URL(fileURLWithPath: savedPath) }
}

struct LogEntry: Identifiable, Equatable {
    let id = UUID()
    let timestamp: String
    let level: String
    let message: String
}

struct AppReleaseInfo: Equatable {
    let version: String
    let pubDate: String
    let notes: String
}

enum AppUpdateState: Equatable {
    case idle
    case checking
    case upToDate
    case available(AppReleaseInfo)
    case failed(String)
}

struct PersonalMember: Identifiable, Decodable, Equatable {
    let fingerprint, name, platform, code: String
    let paused, input: Bool
    let route: String?
    let peerId: String?
    var id: String { fingerprint }
    var status: String { paused ? "已暂停" : route == nil ? "离线" : "在线" }

    enum CodingKeys: String, CodingKey {
        case fingerprint, name, platform, code, paused, input, route
        case peerId = "id"
    }
}

struct PersonalRoster: Decodable {
    struct UpdateTarget: Codable {
        let fingerprint, admission, version, channel: String
        let generation, sequence: UInt64
    }
    struct UpdatePlan: Decodable, Identifiable {
        let summary, details: String
        let targets: [UpdateTarget]
        var id: String { details }
    }
    var updates: UpdatePlan?
    struct Invitation: Decodable {
        let token: UInt64
        let name, code: String
    }
    var members: [PersonalMember] = []
    var joined = false
    var blocked = false
    var pairing = false
    var remaining = 0
    var pending: Invitation?
    var clipboard: String?
    var clipboard_route: String?
    var clipboard_auto: Bool?
    var clipboard_materialized: Bool?
    var clipboard_mimes: [String]?
    var online: [PersonalMember] { members.filter { $0.route != nil } }
    var canPullClipboardText: Bool {
        guard clipboard != nil else { return false }
        if let mimes = clipboard_mimes {
            return mimes.contains("text/plain")
        }
        return true
    }
}

/// Shared pasteboard coordinator used by both `UnbezelStore` and `SyncSmsCodeIntent` so
/// app-initiated writes (including sensitive OTP copies) are never echoed back as ordinary offers.
@MainActor
final class PasteboardCoordinator {
    static let shared = PasteboardCoordinator()

    private(set) var isWriting = false
    private(set) var lastObservedChangeCount: Int = UIPasteboard.general.changeCount

    func writeLocal(text: String, sensitive: Bool, expirationDate: Date? = nil) {
        isWriting = true
        if sensitive {
            let expiry = expirationDate ?? Date().addingTimeInterval(120)
            UIPasteboard.general.setItems(
                [[UTType.plainText.identifier: text]],
                options: [
                    .localOnly: true,
                    .expirationDate: expiry,
                ]
            )
        } else {
            UIPasteboard.general.string = text
        }
        lastObservedChangeCount = UIPasteboard.general.changeCount
        isWriting = false
    }

    @discardableResult
    func syncChangeCount() -> Int {
        let current = UIPasteboard.general.changeCount
        lastObservedChangeCount = current
        return current
    }

    func consumeExternalChange() -> String? {
        let board = UIPasteboard.general
        guard !isWriting, board.changeCount != lastObservedChangeCount else {
            return nil
        }
        lastObservedChangeCount = board.changeCount
        guard let text = board.string, !text.isEmpty else { return nil }
        return text
    }
}

private struct PendingPasteboardWrite {
    let text: String
    let sensitive: Bool
    let receivedAt: Date
    let expiresAt: Date
    let sourceDeviceId: String
    let offerId: UInt64
    let sourceRoute: String
    let allowedFingerprints: Set<String>
    let baselineChangeCount: Int
}

@MainActor
final class UnbezelStore: ObservableObject {
    @Published private(set) var roster = PersonalRoster()
    @Published var personalMessage = ""
    @Published var fileTarget: String?
    @Published var viewTarget: String? {
        didSet { if viewTarget != oldValue { resetPreview() } }
    }
    private var personalPort = 0
    private var personalProtocol = 0
    private var screenRequest: UInt64 = 0
    private var offerRoutes: [UInt64: String] = [:]
    private var pendingPasteboardWrite: PendingPasteboardWrite?

    var canShare: Bool { !roster.online.isEmpty }
    var fileRecipient: String? { fileTarget }
    var canPreview: Bool { viewTarget != nil }
    var viewOnly: Bool {
        guard let viewTarget else { return false }
        return !roster.online.contains { $0.route == viewTarget && $0.input }
    }

    @Published var localDeviceId: String = ""
    @Published var localDeviceName: String = ""
    @Published var deviceFormFactor: String = "iOS"
    @Published var displaySummary: String = ""
    @Published var fingerprint: String = "----"
    @Published var lanIp: String = ""
    @Published var allowAgent: Bool = false
    @Published var discoveredPeers: [DiscoveredLanPeer] = []

    // Clipboard & Shelf
    @Published var lastRemoteClipboard: String = ""
    @Published var clipboardStatus: String = "等待连接后同步"
    @Published var lastOtpSyncSummary: String = ""
    @Published var parkedItems: [ShelfParkedItem] = []
    @Published var receivedFiles: [ReceivedShelfFile] = []

    // Remote Preview & Touchpad
    @Published var remoteScreenshot: UIImage?
    @Published var remoteLogicalWidth: CGFloat = 0
    @Published var remoteLogicalHeight: CGFloat = 0
    @Published var isLoadingScreenshot: Bool = false
    @Published var remoteError: String?
    @Published var remoteTypeInput: String = ""

    // Logs
    @Published var logs: [LogEntry] = []

    // App Updates (check public GitHub Release manifest & guide to TestFlight)
    private var updateChannel = "stable"
    private var reportedAt = Date()
    @Published var updateState: AppUpdateState = .idle {
        didSet {
            reportedAt = Date()
            reportUpdate()
        }
    }
    @Published var showUpdateSheet: Bool = false

    let currentAppVersion: String
    let currentBuildNumber: String

    @Published var table = MobileBoard()
    @Published var tableInvitation: TableInvitation?
    private let bridge = UnbezelCoreBridge.shared
    private let discovery = BonjourDiscovery()
    private let defaults = UserDefaults.standard
    private var foreground = true
    private var backgroundedAt: Date?
    private let deviceIdKey = "unbezel.ios.device_id"
    private let skippedUpdateVersionKey = "unbezel.ios.skipped_update_version"
    static let lastOtpSyncSummaryKey = "unbezel.ios.last_otp_sync_summary"
    private static let manifestURL = URL(string: "https://github.com/yomage-ai/unbezel/releases/latest/download/latest.json")!
    private static let releasePageURL = URL(string: "https://github.com/yomage-ai/unbezel/releases/latest")!
    private static let testFlightURL = URL(string: "itms-beta://")!
    static let smsOtpShortcutTemplateName = "Unbezel 同步短信验证码"
    static let smsOtpShortcutTemplateURL = URL(string: "https://www.icloud.com/shortcuts/33a509ca12844f6ca61deee35b3a258a")!
    private var inboxDirURL: URL
    private var isInitialized = false
    private var hasAutoCheckedUpdate = false

    private static let timeFormatter: DateFormatter = {
        let df = DateFormatter()
        df.dateFormat = "HH:mm:ss"
        return df
    }()

    init() {
        let info = Bundle.main.infoDictionary
        self.currentAppVersion = (info?["CFBundleShortVersionString"] as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .replacingOccurrences(of: "^[vV]", with: "", options: .regularExpression) ?? "0.0.0"
        self.currentBuildNumber = (info?["CFBundleVersion"] as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines) ?? "1"

        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        self.inboxDirURL = docs.appendingPathComponent("UnbezelInbox", isDirectory: true)
        try? FileManager.default.createDirectory(at: inboxDirURL, withIntermediateDirectories: true)

        defaults.removeObject(forKey: "unbezel.ios.savedComputer")
        defaults.removeObject(forKey: "unbezel.ios.last_target")

        let isPad = UIDevice.current.userInterfaceIdiom == .pad
        self.deviceFormFactor = isPad ? "iPad" : "iPhone"
        self.localDeviceName = UIDevice.current.name.isEmpty ? deviceFormFactor : UIDevice.current.name

        if let savedId = defaults.string(forKey: deviceIdKey), !savedId.isEmpty {
            self.localDeviceId = savedId
        } else {
            let prefix = isPad ? "ipad" : "iphone"
            let short = UUID().uuidString.prefix(6).lowercased()
            let generated = "\(prefix)-\(short)"
            defaults.set(generated, forKey: deviceIdKey)
            self.localDeviceId = generated
        }

        setupCallbacks()
        bootEngine()
        ensureBackgroundReadableStorage()
        loadExistingInboxFiles()
        refreshOtpSyncSummary()
        scheduleInitialUpdateCheck()
    }

    static func resolvedDeviceIdentity() -> (inboxDir: String, deviceId: String, deviceName: String) {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        let inbox = docs.appendingPathComponent("UnbezelInbox", isDirectory: true)
        let defaults = UserDefaults.standard
        let isPad = UIDevice.current.userInterfaceIdiom == .pad
        let fallbackForm = isPad ? "iPad" : "iPhone"
        let deviceName = UIDevice.current.name.isEmpty ? fallbackForm : UIDevice.current.name
        let deviceId: String
        if let saved = defaults.string(forKey: "unbezel.ios.device_id"), !saved.isEmpty {
            deviceId = saved
        } else {
            let prefix = isPad ? "ipad" : "iphone"
            let generated = "\(prefix)-\(UUID().uuidString.prefix(6).lowercased())"
            defaults.set(generated, forKey: "unbezel.ios.device_id")
            deviceId = generated
        }
        return (inbox.path, deviceId, deviceName)
    }

    func refreshOtpSyncSummary() {
        lastOtpSyncSummary = defaults.string(forKey: Self.lastOtpSyncSummaryKey) ?? ""
    }

    /// Ensures identity, personal roster, and peer address cache stay readable while locked
    /// after first unlock so iOS 17+ Shortcuts automations can deliver SMS OTPs seamlessly.
    private func ensureBackgroundReadableStorage() {
        let docs = inboxDirURL.deletingLastPathComponent()
        let urls = [
            docs,
            docs.appendingPathComponent("unbezel-identity.json"),
            docs.appendingPathComponent("personal-space-v1.json"),
            docs.appendingPathComponent("personal-peer-addrs-v1.json"),
        ]
        for url in urls where FileManager.default.fileExists(atPath: url.path) {
            try? FileManager.default.setAttributes(
                [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication],
                ofItemAtPath: url.path
            )
        }
    }

    private func setupCallbacks() {
        bridge.setEventHandler { [weak self] jsonStr in
            Task { @MainActor in
                self?.handleCoreEvent(jsonStr)
            }
        }
        discovery.onPeersChanged = { [weak self] peers in
            Task { @MainActor in
                self?.discoveryChanged(peers)
            }
        }
        discovery.onLog = { [weak self] level, msg in
            Task { @MainActor in
                self?.appendLog(level: level, message: msg)
            }
        }
    }

    private func bootEngine() {
        guard !isInitialized else { return }
        isInitialized = true

        let screen = UIScreen.main
        let native = screen.nativeBounds
        let scale = max(Float(screen.scale), 1.0)
        let widthPx = UInt32(max(native.width, 1))
        let heightPx = UInt32(max(native.height, 1))

        let isPad = UIDevice.current.userInterfaceIdiom == .pad
        let approxPpi: Float = isPad ? 264.0 : 460.0
        let physWMm = Float(widthPx) / approxPpi * 25.4
        let physHMm = Float(heightPx) / approxPpi * 25.4

        self.displaySummary = "\(widthPx)×\(heightPx)px · \(Int(physWMm))×\(Int(physHMm))mm"
        self.lanIp = bridge.detectLanIp() ?? "未检测到局域网 IP"

        let res = bridge.initialize(
            deviceId: localDeviceId,
            deviceName: localDeviceName,
            widthPx: widthPx,
            heightPx: heightPx,
            physWMm: physWMm,
            physHMm: physHMm,
            scaleFactor: scale,
            role: "pocket",
            inboxDir: inboxDirURL.path
        )
        if let fp = res["fingerprint"] as? String {
            self.fingerprint = fp
        }
        if let err = res["error"] as? String {
            appendLog(level: "error", message: "初始化失败: \(err)")
        }

        if let info = res["personal"] as? [String: Any] {
            personalPort = info["port"] as? Int ?? 0
            personalProtocol = info["protocol"] as? Int ?? 0
            reportUpdate()
            advertisePersonal()
        } else {
            personalMessage = res["error"] as? String ?? "设备身份初始化失败"
        }
        discovery.startBrowsing(localDeviceId: localDeviceId)
    }

    private func advertisePersonal() {
        guard foreground, personalPort > 0 else { return }
        discovery.startAdvertising(deviceId: localDeviceId, deviceName: localDeviceName,
                                   fingerprint: fingerprint, port: personalPort, version: personalProtocol)
    }

    @discardableResult
    func personal(_ action: String, _ fields: [String: Any] = [:]) -> Bool {
        var request = fields
        request["action"] = action
        if action == "file" { personalMessage = "" }
        if action == "pair" || (action == "respond" && fields["accept"] as? Bool == true) {
            personalMessage = ""
        }
        let result = bridge.personal(request)
        if let error = result["error"] as? String { personalMessage = error; return false }
        return result["ok"] as? Bool == true
    }

    private func resetPreview() {
        screenRequest &+= 1
        remoteScreenshot = nil
        remoteLogicalWidth = 0
        remoteLogicalHeight = 0
        remoteTypeInput = ""
        remoteError = nil
        isLoadingScreenshot = false
    }

    private func updateRoster(_ obj: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: obj),
              let next = try? JSONDecoder().decode(PersonalRoster.self, from: data) else {
            personalMessage = "无法读取设备名册"
            return
        }
        let live = Set(next.online.compactMap(\.route))
        if let fileTarget, !live.contains(fileTarget) { self.fileTarget = nil }
        if let viewTarget, !live.contains(viewTarget) { self.viewTarget = nil }
        offerRoutes = offerRoutes.filter { live.contains($0.value) }
        parkedItems.removeAll { offerRoutes[$0.payloadId] == nil }
        if roster.members != next.members { personalMessage = "" }
        validatePendingPasteboardWrite(against: next)
        let statusChanged = next.clipboard != roster.clipboard
            || next.clipboard_auto != roster.clipboard_auto
            || next.clipboard_materialized != roster.clipboard_materialized
            || next.canPullClipboardText != roster.canPullClipboardText
            || next.online.isEmpty != roster.online.isEmpty
        if statusChanged {
            if next.online.isEmpty {
                clipboardStatus = "等待设备上线"
            } else if next.clipboard == nil {
                clipboardStatus = "已连接，自动同步在线个人设备剪贴板"
            } else if next.clipboard_materialized == true {
                clipboardStatus = "已自动同步到本机剪贴板"
            } else if next.clipboard_auto == true {
                clipboardStatus = "已收到新剪贴板，正自动同步到本机"
            } else if next.canPullClipboardText {
                clipboardStatus = "远端文本较大，可手动拉取到本机"
            } else {
                clipboardStatus = "远端复制了非文本内容（暂不支持自动同步到手机）"
            }
        }
        roster = next
    }

    private func validatePendingPasteboardWrite(against currentRoster: PersonalRoster) {
        guard let pending = pendingPasteboardWrite else { return }
        let now = Date()
        if now >= pending.expiresAt || currentRoster.blocked || !currentRoster.joined {
            pendingPasteboardWrite = nil
            return
        }
        let nextAllowed = Set(currentRoster.members.filter { !$0.paused }.map(\.fingerprint))
        if !pending.allowedFingerprints.isSubset(of: nextAllowed) {
            pendingPasteboardWrite = nil
            return
        }
        let sourceStillConnected = currentRoster.online.contains {
            $0.route == pending.sourceRoute && $0.peerId == pending.sourceDeviceId
        }
        if !sourceStillConnected {
            pendingPasteboardWrite = nil
        }
    }

    private func handlePersonal(_ obj: [String: Any]) {
        let route = obj["route"] as? String
        let token = (obj["token"] as? NSNumber)?.uint64Value
        switch obj["event"] as? String {
        case "listener":
            guard let port = obj["port"] as? Int, (1...65535).contains(port) else { return }
            personalPort = port
            advertisePersonal()
            appendLog(level: "info", message: "局域网监听已恢复，端口 \(port)")
        case "table":
            guard let data = obj["payload"] as? [String: Any] else { return }
            switch data["event"] as? String {
            case "staged":
                if let path = data["path"] as? String {
                    let dir = URL(fileURLWithPath: path).deletingLastPathComponent()
                    let root = FileManager.default.temporaryDirectory.appendingPathComponent("UnbezelTable")
                    if dir.deletingLastPathComponent().standardizedFileURL.path == root.standardizedFileURL.path,
                       UUID(uuidString: dir.lastPathComponent) != nil {
                        try? FileManager.default.removeItem(at: dir)
                    }
                }
            case "invitation":
                if let token = data["token"] as? String, let name = data["name"] as? String,
                   let code = data["code"] as? String, let title = data["title"] as? String {
                    tableInvitation = TableInvitation(id: token, name: peerTitle(name), code: code, title: title)
                }
            case "dismiss":
                if data["token"] as? String == tableInvitation?.id { tableInvitation = nil }
            case "saved":
                table.apply(data)
                loadExistingInboxFiles()
            default: table.apply(data)
            }
        case "roster": updateRoster(obj)
        case "check_update": Task { await checkForUpdates(manual: false) }
        case "error":
            personalMessage = obj["message"] as? String ?? "设备操作失败"
            appendLog(level: "warn", message: personalMessage)
        case "sent":
            personalMessage = obj["ok"] as? Bool == true ? "文件已发出，等待对方接收" : obj["message"] as? String ?? "发送失败"
        case "clipboard_inline":
            let src = obj["source"] as? String ?? "设备"
            let sensitive = (obj["sensitive"] as? Bool) ?? false
            let len = (obj["len"] as? NSNumber)?.intValue ?? 0
            if sensitive {
                appendLog(level: "ok", message: "已自动复制来自 \(src) 的验证码（\(len) 位）")
            } else {
                let label = (obj["label"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
                let origin = label.isEmpty ? src : "\(src) · \(label)"
                appendLog(level: "ok", message: "已自动同步来自 \(origin) 的剪贴板（\(len) 字）")
            }
        case "screen":
            guard let route, route == viewTarget,
                  (obj["request_id"] as? NSNumber)?.uint64Value == screenRequest else { return }
            applyCoreEvent("remote_screenshot", obj)
        case "input":
            guard let route, route == viewTarget else { return }
            applyCoreEvent("remote_action_result", obj)
        case "offer":
            guard let route, let token, roster.online.contains(where: { $0.route == route }) else { return }
            offerRoutes[token] = route
            parkedItems.insert(ShelfParkedItem(payloadId: token, source: obj["source"] as? String ?? "",
                summary: obj["name"] as? String ?? "文件", totalBytes: (obj["bytes"] as? NSNumber)?.uint64Value ?? 0), at: 0)
        case "file":
            if let token { offerRoutes.removeValue(forKey: token); parkedItems.removeAll { $0.payloadId == token } }
            var file = obj
            file["relative_path"] = obj["name"]
            file["saved_path"] = obj["path"]
            file["blake3"] = obj["hash"]
            applyCoreEvent("file_received", file)
        default: break
        }
    }

    // MARK: - Connection Controls

    private func discoveryChanged(_ peers: [DiscoveredLanPeer]) {
        let peers = peers.filter { $0.supportsTables && !$0.fingerprint.isEmpty && $0.fingerprint.uppercased() != "UNKNOWN" }
        discoveredPeers = peers
        if personalPort > 0 {
            personal("nearby", ["peers": peers.map {
                ["code": $0.fingerprint, "addr": $0.addr]
            }])
        }
    }

    func refreshDiscovery() {
        lanIp = bridge.detectLanIp() ?? lanIp
        discovery.refresh()
        if personalPort > 0 { personal("refresh") }
    }

    func updateAllowAgent(_ newValue: Bool) {
        allowAgent = newValue
        bridge.setAllowAgent(newValue)
    }

    // MARK: - Clipboard

    func pasteboardDidChange() {
        guard foreground, UIApplication.shared.applicationState == .active, canShare else { return }
        if let text = PasteboardCoordinator.shared.consumeExternalChange() {
            bridge.pushClipboard(text)
        }
    }

    func pushLocalClipboard() {
        guard let text = UIPasteboard.general.string, !text.isEmpty else {
            clipboardStatus = "本机剪贴板为空（仅支持文本）"
            appendLog(level: "warn", message: "本机系统剪贴板暂无文本内容")
            return
        }
        bridge.pushClipboard(text)
        clipboardStatus = "已共享到在线设备（\(text.count) 字）"
        appendLog(level: "ok", message: "已推送本机剪贴板（\(text.count) 字）")
    }

    func pullRemoteClipboard() {
        if let token = roster.clipboard, personal("paste", ["token": token]) { clipboardStatus = "正在复制…" }
    }

    // MARK: - SMS OTP Quick Setup

    func copyLocalOnly(_ text: String, expiresAfter seconds: TimeInterval = 60) {
        PasteboardCoordinator.shared.writeLocal(
            text: text,
            sensitive: true,
            expirationDate: Date().addingTimeInterval(seconds)
        )
    }

    func openSmsOtpShortcutTemplate() async -> Bool {
        await UIApplication.shared.open(Self.smsOtpShortcutTemplateURL)
    }

    func openSmsOtpShortcutEditor() async -> Bool {
        var components = URLComponents()
        components.scheme = "shortcuts"
        components.host = "open-shortcut"
        components.queryItems = [
            URLQueryItem(name: "name", value: Self.smsOtpShortcutTemplateName),
        ]
        var candidates: [URL] = []
        if let editorURL = components.url {
            candidates.append(editorURL)
        }
        for raw in ["shortcuts://automations", "shortcuts://"] {
            if let url = URL(string: raw) {
                candidates.append(url)
            }
        }
        for url in candidates {
            if await UIApplication.shared.open(url) {
                return true
            }
        }
        return false
    }

    func openShortcutsCreateAutomation() async -> Bool {
        let candidates = [
            "shortcuts://create-automation",
            "shortcuts://automations",
            "shortcuts://",
        ].compactMap(URL.init(string:))
        for url in candidates {
            if await UIApplication.shared.open(url) {
                return true
            }
        }
        return false
    }

    func sendTestOtp() async -> (ok: Bool, code: String?, message: String) {
        if roster.blocked {
            return (false, nil, "名册未能保存，请先回到「连接」页点击「重新保存」")
        }
        if !roster.joined {
            return (false, nil, "请先在「连接」页添加一台个人设备后再测试")
        }
        if roster.online.isEmpty {
            return (false, nil, "当前没有在线的个人设备，请先在电脑或其他设备上打开 Unbezel")
        }

        let synthetic = String(format: "%06d", Int.random(in: 100_000...999_999))
        let sampleMessage = "【Unbezel 测试】您的验证码为 \(synthetic)，5分钟内有效"
        let extracted = await Task.detached(priority: .userInitiated) {
            UnbezelCoreBridge.shared.extractOtp(sampleMessage)
        }.value

        guard let otp = extracted else {
            return (false, nil, "验证码识别自检失败，请稍后重试")
        }

        PasteboardCoordinator.shared.writeLocal(text: otp.code, sensitive: true)
        let sent = await Task.detached(priority: .userInitiated) {
            UnbezelCoreBridge.shared.pushOtp(code: otp.code, sender: nil)
        }.value

        if sent > 0 {
            appendLog(level: "ok", message: "已发送测试验证码到 \(sent) 台在线设备")
            return (true, otp.code, "已发送测试验证码 \(otp.code) 到 \(sent) 台在线设备，现在去电脑按 ⌘V / Ctrl+V 即可验证。")
        }
        return (false, nil, "暂未送到在线设备，请确认两台设备在同一局域网且保持连接。")
    }

    func onAppEnteredBackground() {
        guard foreground else { return }
        foreground = false
        backgroundedAt = Date()
        ensureBackgroundReadableStorage()
        discovery.stopAdvertising()
        discovery.stopBrowsing()
    }

    func onAppBecameActive() {
        let currentCount = UIPasteboard.general.changeCount
        foreground = true
        validatePendingPasteboardWrite(against: roster)
        if let pending = pendingPasteboardWrite {
            pendingPasteboardWrite = nil
            if Date() < pending.expiresAt && currentCount == pending.baselineChangeCount {
                PasteboardCoordinator.shared.writeLocal(
                    text: pending.text,
                    sensitive: pending.sensitive,
                    expirationDate: pending.expiresAt
                )
            } else {
                PasteboardCoordinator.shared.syncChangeCount()
            }
        } else {
            PasteboardCoordinator.shared.syncChangeCount()
        }
        refreshOtpSyncSummary()
        if let since = backgroundedAt {
            backgroundedAt = nil
            let elapsed = max(0, Int(Date().timeIntervalSince(since) * 1000))
            if personalPort > 0 {
                personal("wake", ["background_ms": elapsed])
            }
        }
        refreshDiscovery()
    }

    // MARK: - Spatial Shelf

    func sendPickedFile(url: URL) {
        let needsScope = url.startAccessingSecurityScopedResource()
        defer {
            if needsScope {
                url.stopAccessingSecurityScopedResource()
            }
        }
        do {
            let stagingDir = FileManager.default.temporaryDirectory
                .appendingPathComponent("unbezel-outgoing", isDirectory: true)
                .appendingPathComponent(UUID().uuidString, isDirectory: true)
            try FileManager.default.createDirectory(at: stagingDir, withIntermediateDirectories: true)
            let dest = stagingDir.appendingPathComponent(url.lastPathComponent)
            if FileManager.default.fileExists(atPath: dest.path) {
                try FileManager.default.removeItem(at: dest)
            }
            try FileManager.default.copyItem(at: url, to: dest)
            guard let fileTarget else { personalMessage = "请重新选择接收设备"; return }
            personal("file", ["target": fileTarget, "path": dest.path])
        } catch {
            appendLog(level: "error", message: "读取所选文件失败: \(error.localizedDescription)")
        }
    }

    func takeShelfItem(_ item: ShelfParkedItem) {
        guard offerRoutes[item.payloadId] != nil else { return }
        personal("take", ["token": item.payloadId])
        parkedItems.removeAll { $0.payloadId == item.payloadId }
        appendLog(level: "info", message: "正在接收「\(item.summary)」...")
    }

    // MARK: - Remote Desktop Preview & Control

    func refreshRemoteScreenshot() {
        guard let viewTarget else {
            remoteError = "请先选择在线设备"
            return
        }
        isLoadingScreenshot = true
        remoteError = nil
        screenRequest &+= 1
        if !personal("screen", ["target": viewTarget, "request": screenRequest]) { isLoadingScreenshot = false }
    }

    func sendRemoteClick(normalizedX: CGFloat, normalizedY: CGFloat, button: UInt8 = 0, count: UInt8 = 1) {
        guard remoteLogicalWidth > 0, remoteLogicalHeight > 0 else { return }
        let x = Float(max(0, min(1, normalizedX)) * remoteLogicalWidth)
        let y = Float(max(0, min(1, normalizedY)) * remoteLogicalHeight)
        guard let viewTarget, !viewOnly, remoteScreenshot != nil else { return }
        personal("click", ["target": viewTarget, "x": x, "y": y, "button": button, "count": count])
    }

    func sendRemoteScroll(dx: Float, dy: Float) {
        guard let viewTarget, !viewOnly, remoteScreenshot != nil else { return }
        personal("scroll", ["target": viewTarget, "dx": dx, "dy": dy])
    }

    func sendRemoteText() {
        let text = remoteTypeInput
        guard !text.isEmpty else { return }
        guard let viewTarget, !viewOnly, remoteScreenshot != nil else { return }
        personal("text", ["target": viewTarget, "text": text])
        remoteTypeInput = ""
    }

    func exportLogsText() -> String {
        logs.map { "[\($0.timestamp)] [\($0.level.uppercased())] \($0.message)" }.joined(separator: "\n")
    }

    // MARK: - App Update Check & TestFlight Prompt

    var availableRelease: AppReleaseInfo? {
        if case .available(let release) = updateState {
            return release
        }
        return nil
    }

    var hasUpdateNotice: Bool {
        guard let version = availableRelease?.version else { return false }
        return defaults.string(forKey: skippedUpdateVersionKey).map(Self.normalizeVersion) != version
    }

    private func scheduleInitialUpdateCheck() {
        guard !hasAutoCheckedUpdate else { return }
        hasAutoCheckedUpdate = true
        Task { [weak self] in
            try? await Task.sleep(nanoseconds: 1_500_000_000)
            await self?.checkForUpdates(manual: false)
        }
    }

    private func reportUpdate() {
        guard personalPort > 0 else { return }
        var info: [String: Any] = [
            "current": currentAppVersion, "channel": updateChannel, "installable": false,
            "at_ms": UInt64(reportedAt.timeIntervalSince1970 * 1000)
        ]
        switch updateState {
        case .idle: info["stage"] = "idle"
        case .checking: info["stage"] = "checking"
        case .upToDate: info["stage"] = "up_to_date"
        case .failed: info["stage"] = "failed"
        case .available(let release):
            info["stage"] = "available"
            info["available"] = release.version
        }
        personal("report_update", ["info": info])
    }

    func installUpdates(_ plan: PersonalRoster.UpdatePlan) {
        guard let data = try? JSONEncoder().encode(plan.targets),
              let targets = try? JSONSerialization.jsonObject(with: data) else { return }
        personal("install_updates", ["targets": targets])
    }

    func checkForUpdates(manual: Bool) async {
        if case .checking = updateState { return }
        updateState = .checking

        var request = URLRequest(url: Self.manifestURL)
        request.cachePolicy = .reloadIgnoringLocalCacheData
        request.timeoutInterval = 15
        request.setValue("Unbezel-iOS-Updater", forHTTPHeaderField: "User-Agent")

        do {
            let (data, response) = try await URLSession.shared.data(for: request)
            guard let http = response as? HTTPURLResponse else {
                throw URLError(.badServerResponse)
            }
            guard (200...299).contains(http.statusCode) else {
                throw NSError(
                    domain: "UnbezelUpdater",
                    code: http.statusCode,
                    userInfo: [NSLocalizedDescriptionKey: "服务器返回 HTTP \(http.statusCode)"]
                )
            }
            guard let obj = try JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let rawVersion = obj["version"] as? String else {
                throw NSError(
                    domain: "UnbezelUpdater",
                    code: -1,
                    userInfo: [NSLocalizedDescriptionKey: "更新清单格式无效"]
                )
            }

            updateChannel = obj["channel"] as? String ?? "stable"
            let latestVersion = Self.normalizeVersion(rawVersion)
            let pubDate = (obj["pub_date"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let notes = (obj["notes"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""

            if !latestVersion.isEmpty && Self.isNewerVersion(latestVersion, than: currentAppVersion) {
                let release = AppReleaseInfo(version: latestVersion, pubDate: pubDate, notes: notes)
                updateState = .available(release)
                appendLog(level: "info", message: "发现新版本 v\(latestVersion)（当前 v\(currentAppVersion)）")

                if manual {
                    showUpdateSheet = true
                }
            } else {
                updateState = .upToDate
                if manual {
                    appendLog(level: "info", message: "当前已是最新版本 v\(currentAppVersion)")
                }
            }
        } catch {
            let msg = error.localizedDescription.isEmpty ? "无法连接更新服务器" : error.localizedDescription
            updateState = .failed(msg)
            appendLog(level: "warn", message: "检查更新失败: \(msg)")
        }
    }

    func skipUpdate(version: String) {
        defaults.set(Self.normalizeVersion(version), forKey: skippedUpdateVersionKey)
        showUpdateSheet = false
    }

    func openTestFlightForUpdate() {
        UIApplication.shared.open(Self.testFlightURL, options: [:]) { success in
            if !success {
                UIApplication.shared.open(Self.releasePageURL, options: [:], completionHandler: nil)
            }
        }
    }

    func openGitHubReleases() {
        UIApplication.shared.open(Self.releasePageURL, options: [:], completionHandler: nil)
    }

    private static func normalizeVersion(_ raw: String) -> String {
        var trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.hasPrefix("v") || trimmed.hasPrefix("V") {
            trimmed.removeFirst()
        }
        return trimmed
    }

    private static func isNewerVersion(_ latestRaw: String, than currentRaw: String) -> Bool {
        func parse(_ raw: String) -> ([Int], String)? {
            let clean = normalizeVersion(raw).split(separator: "+", maxSplits: 1).first.map(String.init) ?? ""
            guard !clean.isEmpty else { return nil }
            let dashParts = clean.split(separator: "-", maxSplits: 1)
            let coreStr = String(dashParts[0])
            let preStr = dashParts.count > 1 ? String(dashParts[1]) : ""
            let nums = coreStr.split(separator: ".").compactMap { Int($0) }
            guard !nums.isEmpty, nums.count == coreStr.split(separator: ".").count else { return nil }
            return (nums, preStr)
        }

        guard let latest = parse(latestRaw), let current = parse(currentRaw) else { return false }
        let count = max(latest.0.count, current.0.count)
        for i in 0..<count {
            let l = i < latest.0.count ? latest.0[i] : 0
            let c = i < current.0.count ? current.0[i] : 0
            if l != c { return l > c }
        }
        if latest.1.isEmpty && !current.1.isEmpty { return true }
        if !latest.1.isEmpty && current.1.isEmpty { return false }
        return latest.1 > current.1
    }

    // MARK: - Core JSON Event Handling

    private func handleCoreEvent(_ jsonStr: String) {
        let obj = UnbezelCoreBridge.parseJson(jsonStr)
        guard let type = obj["type"] as? String else { return }

        if type == "personal" { handlePersonal(obj); return }
        applyCoreEvent(type, obj)
    }

    private func applyCoreEvent(_ type: String, _ obj: [String: Any]) {
        switch type {
        case "log":
            let level = (obj["level"] as? String) ?? "info"
            let message = (obj["message"] as? String) ?? ""
            appendLog(level: level, message: message)
        case "clipboard_write":
            if let text = obj["text"] as? String {
                let sensitive = (obj["sensitive"] as? Bool) ?? false
                let autoSync = (obj["auto_sync"] as? Bool) ?? true
                let source = obj["source"] as? String
                let offerId = (obj["offer_id"] as? NSNumber)?.uint64Value ?? 0
                lastRemoteClipboard = sensitive
                    ? "验证码已复制到本机剪贴板（\(text.count) 位）"
                    : text
                if foreground && UIApplication.shared.applicationState == .active {
                    pendingPasteboardWrite = nil
                    PasteboardCoordinator.shared.writeLocal(text: text, sensitive: sensitive)
                } else if roster.joined && !roster.blocked,
                          let source,
                          let matchedRoute = roster.online.first(where: { $0.peerId == source })?.route {
                    let now = Date()
                    let ttl: TimeInterval = sensitive ? 120 : 300
                    pendingPasteboardWrite = PendingPasteboardWrite(
                        text: text,
                        sensitive: sensitive,
                        receivedAt: now,
                        expiresAt: now.addingTimeInterval(ttl),
                        sourceDeviceId: source,
                        offerId: offerId,
                        sourceRoute: matchedRoute,
                        allowedFingerprints: Set(roster.members.filter { !$0.paused }.map(\.fingerprint)),
                        baselineChangeCount: UIPasteboard.general.changeCount
                    )
                }
                if sensitive {
                    clipboardStatus = autoSync
                        ? "已自动同步验证码到本机剪贴板（\(text.count) 位）"
                        : "已手动拉取验证码到本机剪贴板（\(text.count) 位）"
                } else {
                    clipboardStatus = autoSync
                        ? "已自动同步到本机剪贴板（\(text.count) 字）"
                        : "已手动拉取到本机剪贴板（\(text.count) 字）"
                }
            }
        case "file_received":
            let rel = (obj["relative_path"] as? String) ?? "file"
            let saved = (obj["saved_path"] as? String) ?? ""
            let bytes = (obj["bytes"] as? NSNumber)?.uint64Value ?? 0
            let hash = (obj["blake3"] as? String) ?? ""
            let file = ReceivedShelfFile(
                relativePath: rel,
                savedPath: saved,
                bytes: bytes,
                blake3Prefix: hash,
                receivedAt: Date()
            )
            receivedFiles.insert(file, at: 0)
        case "screenshot_request":
            let reqId = (obj["request_id"] as? NSNumber)?.uint64Value ?? 0
            let maxW = (obj["max_width"] as? NSNumber)?.uint32Value ?? 1080
            captureAppWindowForRemote(requestId: reqId, maxWidth: maxW)
        case "remote_screenshot":
            isLoadingScreenshot = false
            let ok = (obj["ok"] as? Bool) ?? false
            if ok, let b64 = obj["png_base64"] as? String,
               let data = Data(base64Encoded: b64),
               let image = UIImage(data: data) {
                remoteScreenshot = image
                remoteLogicalWidth = CGFloat((obj["logical_width"] as? NSNumber)?.doubleValue ?? Double(image.size.width))
                remoteLogicalHeight = CGFloat((obj["logical_height"] as? NSNumber)?.doubleValue ?? Double(image.size.height))
                remoteError = nil
            } else {
                remoteScreenshot = nil
                remoteError = (obj["error"] as? String) ?? "对端未开启允许远端截屏或获取失败"
            }
        case "remote_action_result":
            let ok = (obj["ok"] as? Bool) ?? false
            if !ok, let err = obj["error"] as? String {
                remoteError = err
                appendLog(level: "warn", message: "远端操控被拒绝或失败: \(err)")
            }
        default:
            break
        }
    }

    private func captureAppWindowForRemote(requestId: UInt64, maxWidth: UInt32) {
        guard let scene = UIApplication.shared.connectedScenes
            .compactMap({ $0 as? UIWindowScene })
            .first(where: { $0.activationState == .foregroundActive }),
              let window = scene.windows.first(where: { $0.isKeyWindow }) ?? scene.windows.first
        else {
            bridge.completeScreenshot(
                requestId: requestId,
                pngData: nil,
                width: 0,
                height: 0,
                error: "Unbezel 不在前台，无法截取应用画面"
            )
            return
        }

        let bounds = window.bounds
        let targetScale: CGFloat
        let maxW = CGFloat(max(maxWidth, 320))
        if bounds.width * window.screen.scale > maxW {
            targetScale = maxW / max(bounds.width, 1)
        } else {
            targetScale = window.screen.scale
        }
        let format = UIGraphicsImageRendererFormat()
        format.scale = targetScale
        format.opaque = true

        let renderer = UIGraphicsImageRenderer(bounds: bounds, format: format)
        let img = renderer.image { _ in
            window.drawHierarchy(in: bounds, afterScreenUpdates: false)
        }
        guard let png = img.pngData() else {
            bridge.completeScreenshot(
                requestId: requestId,
                pngData: nil,
                width: 0,
                height: 0,
                error: "PNG 编码失败"
            )
            return
        }
        let outW = UInt32(img.size.width * img.scale)
        let outH = UInt32(img.size.height * img.scale)
        bridge.completeScreenshot(requestId: requestId, pngData: png, width: outW, height: outH, error: nil)
    }

    private func loadExistingInboxFiles() {
        guard let urls = FileManager.default.enumerator(at: inboxDirURL,
            includingPropertiesForKeys: [.fileSizeKey, .contentModificationDateKey, .isRegularFileKey],
            options: [.skipsHiddenFiles]) else { return }
        let items = urls.compactMap { element -> ReceivedShelfFile? in
            guard let url = element as? URL else { return nil }
            let vals = try? url.resourceValues(forKeys: [.fileSizeKey, .contentModificationDateKey, .isRegularFileKey])
            guard vals?.isRegularFile == true else { return nil }
            return ReceivedShelfFile(
                relativePath: url.lastPathComponent,
                savedPath: url.path,
                bytes: UInt64(vals?.fileSize ?? 0),
                blake3Prefix: "已保存",
                receivedAt: vals?.contentModificationDate ?? Date()
            )
        }.sorted { $0.receivedAt > $1.receivedAt }
        receivedFiles = items
    }

    func appendLog(level: String, message: String) {
        let ts = Self.timeFormatter.string(from: Date())
        logs.insert(LogEntry(timestamp: ts, level: level, message: message), at: 0)
        if logs.count > 200 {
            logs.removeLast(logs.count - 200)
        }
    }
}

func peerTitle(_ raw: String) -> String {
    let value = raw.trimmingCharacters(in: .whitespacesAndNewlines)
    for (start, end) in [("Unbezel (", ")"), ("Unbezel（", "）"), ("Unbezel （", "）")] {
        if value.hasPrefix(start), value.hasSuffix(end) {
            let name = value.dropFirst(start.count).dropLast().trimmingCharacters(in: .whitespaces)
            if !name.isEmpty { return name }
        }
    }
    return raw
}

struct TableInvitation: Identifiable {
    let id, name, code, title: String
}

struct TableParty: Identifiable {
    let id, label, circle: String
    let mine: Bool
}

struct MobileCard: Identifiable {
    let id, circle, name, owner, text, note: String
    let bytes: UInt64
    let count: Int
    var mine = false
    var online = true
    var preview: UIImage?
    var position: [Double]?
    var slot: Int?
    var layer: UInt64 = 0
    var progress: Double?
    var rate: UInt64 = 0
    var files: [URL] = []
    var failed = false
}

struct MobileBoard {
    var memberCodes: [String: Set<String>] = [:]
    var members: [TableParty] = []
    var created: String?
    var circles: [[String]] = []
    var cards: [MobileCard] = []
    var messageCircle: String?
    var message = "" { didSet { messageCircle = nil } }

    mutating func apply(_ obj: [String: Any]) {
        let event = obj["event"] as? String
        if event == "created" { created = obj["circle"] as? String; return }
        if event == "catalog" {
            let details = obj["details"] as? [String: [String: Any]] ?? [:]
            memberCodes = details.mapValues { row in
                Set((row["codes"] as? [String] ?? []).map { $0.uppercased() })
            }
            members = (obj["members"] as? [[String: Any]] ?? []).compactMap { row in
                guard let id = row["id"] as? String, let label = row["label"] as? String,
                      let circle = row["circle"] as? String else { return nil }
                return TableParty(id: id, label: peerTitle(label), circle: circle, mine: row["mine"] as? Bool ?? false)
            }
            circles = (obj["circles"] as? [[String]] ?? []).filter { $0.count == 2 }
            let old = cards
            cards = (obj["cards"] as? [[String: Any]] ?? []).compactMap { row in
                guard let key = row["key"] as? String, let circle = row["circle"] as? String else { return nil }
                var card = old.first { $0.id == key && $0.circle == circle } ?? MobileCard(
                    id: key, circle: circle, name: row["name"] as? String ?? "文件",
                    owner: peerTitle(row["owner"] as? String ?? ""), text: row["text"] as? String ?? "",
                    note: row["note"] as? String ?? "", bytes: (row["size"] as? NSNumber)?.uint64Value ?? 0,
                    count: row["count"] as? Int ?? 1)
                if let online = row["online"] as? Bool {
                    card.online = online
                    card.slot = row["slot"] as? Int
                    card.mine = row["mine"] as? Bool ?? false
                    card.position = row["position"] as? [Double]
                    card.layer = (row["revision"] as? NSNumber)?.uint64Value ?? 0
                    if card.preview == nil, let image = row["preview"] as? String, let data = Data(base64Encoded: image) {
                        card.preview = UIImage(data: data)
                    }
                }
                return card
            }
            return
        }
        if event == "message" {
            message = obj["message"] as? String ?? ""
            messageCircle = obj["circle"] as? String
            return
        }
        guard let key = obj["key"] as? String, let i = cards.firstIndex(where: { $0.id == key }) else { return }
        switch event {
        case "image":
            if let raw = obj["image"] as? String, let data = Data(base64Encoded: raw) {
                cards[i].preview = UIImage(data: data)
            }
        case "layout":
            cards[i].slot = obj["slot"] as? Int
            cards[i].position = obj["position"] as? [Double]
            cards[i].layer = (obj["revision"] as? NSNumber)?.uint64Value ?? 0
        case "progress":
            cards[i].failed = false
            cards[i].progress = obj["fraction"] as? Double
            cards[i].rate = (obj["rate"] as? NSNumber)?.uint64Value ?? 0
        case "failed":
            cards[i].failed = true
            cards[i].progress = nil
            message = obj["message"] as? String ?? "接收失败，请重试"
            messageCircle = cards[i].circle
        case "saved":
            cards[i].progress = nil
            cards[i].files = (obj["paths"] as? [String] ?? []).map { URL(fileURLWithPath: $0) }
            message = "已保存到「文件」中的 UnbezelInbox"
            messageCircle = cards[i].circle
        default: break
        }
    }
}

extension UnbezelStore {
    func tableRequest(_ action: String, key: String = "", circle: String = "", text: String = "") {
        let request = ["action": action, "key": key, "circle": circle, "text": text]
        tableCommand(request)
    }

    func tableCommand(_ request: [String: Any]) {
        var body = request
        if body["action"] as? String == "post", body["request_id"] == nil { body["request_id"] = UUID().uuidString }
        if !personal("table", ["request": body]) { table.message = personalMessage }
    }

    func respondToTable(_ invitation: TableInvitation, accept: Bool) {
        tableCommand(["action": "respond", "token": invitation.id, "accept": accept])
    }

    func postFile(_ url: URL, circle: String, temporary: Bool = false) {
        guard table.circles.contains(where: { $0.first == circle }) else { return }
        Task {
            do {
                let request = try await Task.detached(priority: .userInitiated) {
                    let access = url.startAccessingSecurityScopedResource()
                    defer { if access { url.stopAccessingSecurityScopedResource() } }
                    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("UnbezelTable").appendingPathComponent(UUID().uuidString)
                    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
                    let copy = dir.appendingPathComponent(url.lastPathComponent)
                    if temporary { try FileManager.default.moveItem(at: url, to: copy) }
                    else { try FileManager.default.copyItem(at: url, to: copy) }
                    var body: [String: Any] = ["action": "post", "path": copy.path, "circle": circle]
                    let options: [CFString: Any] = [kCGImageSourceCreateThumbnailFromImageAlways: true,
                        kCGImageSourceCreateThumbnailWithTransform: true, kCGImageSourceThumbnailMaxPixelSize: 176]
                    if let source = CGImageSourceCreateWithURL(copy as CFURL, nil),
                       let image = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) {
                        let w = image.width, h = image.height
                        var pixels = Data(count: w*h*4)
                        pixels.withUnsafeMutableBytes { raw in
                            let ctx = CGContext(data: raw.baseAddress, width: w, height: h, bitsPerComponent: 8,
                                bytesPerRow: w*4, space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
                            ctx?.draw(image, in: CGRect(x: 0, y: 0, width: w, height: h))
                        }
                        body["rgba"] = pixels.base64EncodedString()
                        body["width"] = w
                        body["height"] = h
                    }
                    return body
                }.value
                guard table.circles.contains(where: { $0.first == circle }) else { return }
                tableCommand(request)
            } catch { table.message = "读取文件失败，" + error.localizedDescription }
        }
    }
}
