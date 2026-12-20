import Foundation
import UIKit

enum ConnectionMode: String {
    case idle
    case listening
    case connecting
    case connected

    var label: String {
        switch self {
        case .idle: return "未连接"
        case .listening: return "等待电脑连接"
        case .connecting: return "正在连接..."
        case .connected: return "已连接"
        }
    }
}

struct SavedComputer: Codable {
    let id: String
    let name: String
    let platform: String
    let pin: String
    let address: String
    var automatic = true
    var paused = false
    var identityChanged = false

    func matches(_ computer: DiscoveredLanPeer) -> Bool {
        let code = computer.fingerprint.replacingOccurrences(of: "-", with: "").lowercased()
        return id == computer.id && (code.isEmpty || code == pin.lowercased() || code == pin.prefix(12).lowercased())
    }
}

struct ConnectedPeerInfo: Equatable {
    let id: String
    let name: String
    let platform: String
    let pixelWidth: Int
    let pixelHeight: Int
    let physicalWidthMm: Double
    let physicalHeightMm: Double
}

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
    var id: String { fingerprint }
    var status: String { paused ? "已暂停" : route == nil ? "离线" : "在线" }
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
    var history = false
    var joined = false
    var blocked = false
    var pairing = false
    var remaining = 0
    var pending: Invitation?
    var clipboard: String?
    var online: [PersonalMember] { members.filter { $0.route != nil } }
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
    private var pasteboardChange = UIPasteboard.general.changeCount
    private var writingPasteboard = false

    var canShare: Bool { roster.history ? !roster.online.isEmpty : mode == .connected }
    var fileRecipient: String? { roster.history ? fileTarget : mode == .connected ? peer?.id : nil }
    var canPreview: Bool { roster.history ? viewTarget != nil : mode == .connected }
    var viewOnly: Bool {
        guard roster.history, let viewTarget else { return false }
        return !roster.online.contains { $0.route == viewTarget && $0.input }
    }

    @Published var mode: ConnectionMode = .idle
    @Published var localDeviceId: String = ""
    @Published var localDeviceName: String = ""
    @Published var deviceFormFactor: String = "iOS"
    @Published var displaySummary: String = ""
    @Published var fingerprint: String = "----"
    @Published var lanIp: String = ""
    @Published var listenAddr: String = ""
    @Published var targetInput: String = ""
    @Published var peer: ConnectedPeerInfo?
    @Published var rttMs: Double?
    @Published var allowAgent: Bool = false
    @Published var discoveredPeers: [DiscoveredLanPeer] = []

    // Clipboard & Shelf
    @Published var lastRemoteClipboard: String = ""
    @Published var clipboardStatus: String = "等待连接后同步"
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

    @Published private var localTable = MobileBoard()
    @Published private var legacyTable = MobileBoard()
    @Published var tableInvitation: TableInvitation?
    var usesLocalTable: Bool { roster.history || mode != .connected }
    var tablePeer: String? { usesLocalTable ? "local-table" : peer?.id }
    var table: MobileBoard {
        get { usesLocalTable ? localTable : legacyTable }
        set { if usesLocalTable { localTable = newValue } else { legacyTable = newValue } }
    }
    private let bridge = UnbezelCoreBridge.shared
    private let discovery = BonjourDiscovery()
    private let defaults = UserDefaults.standard
    private let computerKey = "unbezel.ios.savedComputer"
    @Published private(set) var computer: SavedComputer? {
        didSet {
            if let computer { defaults.set(try? JSONEncoder().encode(computer), forKey: computerKey) }
            else { defaults.removeObject(forKey: computerKey) }
        }
    }
    @Published var connectionHint = ""
    private var retryTask: Task<Void, Never>?
    private var retryCount = 0
    private var attempt: Int64 = 0
    private var attemptingAddress = ""
    private var attemptStarted: Date?
    private var foreground = true
    private var listening = false
    private var reconnectAllowed = true
    private var autoAttempt = false
    private var lastDiscoveryRefresh = Date.distantPast
    private let lastTargetKey = "unbezel.ios.last_target"
    private let deviceIdKey = "unbezel.ios.device_id"
    private let skippedUpdateVersionKey = "unbezel.ios.skipped_update_version"
    private static let manifestURL = URL(string: "https://github.com/yomage-ai/unbezel/releases/latest/download/latest.json")!
    private static let releasePageURL = URL(string: "https://github.com/yomage-ai/unbezel/releases/latest")!
    private static let testFlightURL = URL(string: "itms-beta://")!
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

        if let data = defaults.data(forKey: computerKey),
           let saved = try? JSONDecoder().decode(SavedComputer.self, from: data),
           saved.pin.count == 64, !saved.id.isEmpty {
            self.computer = saved
            if saved.identityChanged { connectionHint = "请核对配对码，取消配对后重新连接。" }
        }
        self.targetInput = computer?.address ?? defaults.string(forKey: lastTargetKey) ?? ""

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
        scheduleReconnect(after: 0.9)
        loadExistingInboxFiles()
        scheduleInitialUpdateCheck()
    }

    var isBusyOrConnected: Bool {
        mode != .idle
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
            roster.history = info["history"] as? Bool ?? false
            personalPort = info["port"] as? Int ?? 0
            personalProtocol = info["protocol"] as? Int ?? 0
            reportUpdate()
            advertisePersonal()
        } else {
            personalMessage = res["error"] as? String ?? "设备身份初始化失败"
            reconnectAllowed = false
        }
        discovery.startBrowsing(localDeviceId: localDeviceId)
    }

    private func advertisePersonal() {
        guard personalPort > 0 else { return }
        discovery.startAdvertising(deviceId: localDeviceId, deviceName: localDeviceName,
                                   fingerprint: fingerprint, port: personalPort, version: personalProtocol, tables: true)
    }

    @discardableResult
    func personal(_ action: String, _ fields: [String: Any] = [:]) -> Bool {
        var request = fields
        request["action"] = action
        if action == "file" { personalMessage = "" }
        if action == "pair" || (action == "respond" && fields["accept"] as? Bool == true) {
            retryTask?.cancel()
            if mode != .idle || listening { stopSession() }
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
        if next.history && !roster.history {
            retryTask?.cancel()
            peer = nil
            mode = .idle
            legacyTable = MobileBoard()
            parkedItems.removeAll()
            resetPreview()
        }
        if next.history {
            let live = Set(next.online.compactMap(\.route))
            if let fileTarget, !live.contains(fileTarget) { self.fileTarget = nil }
            if let viewTarget, !live.contains(viewTarget) { self.viewTarget = nil }
            offerRoutes = offerRoutes.filter { live.contains($0.value) }
            parkedItems.removeAll { offerRoutes[$0.payloadId] == nil }
            if roster.members != next.members { personalMessage = "" }
            if next.clipboard != roster.clipboard || next.online.isEmpty != roster.online.isEmpty {
                clipboardStatus = next.online.isEmpty ? "等待设备上线" :
                    next.clipboard == nil ? "可同步到在线的个人设备" : "有新的剪贴板内容，可复制到本机"
            }
        }
        roster = next
    }

    private func handlePersonal(_ obj: [String: Any]) {
        let route = obj["route"] as? String
        let token = (obj["token"] as? NSNumber)?.uint64Value
        switch obj["event"] as? String {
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
                localTable.apply(data)
                loadExistingInboxFiles()
            default: localTable.apply(data)
            }
        case "roster": updateRoster(obj)
        case "check_update": Task { await checkForUpdates(manual: false) }
        case "error":
            personalMessage = obj["message"] as? String ?? "设备操作失败"
            appendLog(level: "warn", message: personalMessage)
        case "sent":
            personalMessage = obj["ok"] as? Bool == true ? "文件已发出，等待对方接收" : obj["message"] as? String ?? "发送失败"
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

    func startListen() {
        guard mode == .idle else { return }
        retryTask?.cancel()
        reconnectAllowed = false
        listening = true
        let res = bridge.startListen(port: 0, side: "bottom", allowAgent: allowAgent)
        if let ok = res["ok"] as? Bool, ok {
            let addr = (res["addr"] as? String) ?? ""
            let port = (res["port"] as? Int) ?? 0
            self.listenAddr = addr
            self.lanIp = bridge.detectLanIp() ?? self.lanIp
            discovery.startAdvertising(
                deviceId: localDeviceId,
                deviceName: localDeviceName,
                fingerprint: fingerprint,
                port: port
            )
        } else {
            listening = false
            reconnectAllowed = true
            scheduleReconnect()
            let err = res["error"] as? String ?? "请重试"
            appendLog(level: "error", message: "启动监听失败: \(err)")
        }
    }

    var showsComputer: Bool {
        guard let computer, !listening else { return false }
        if let peer { return peer.id == computer.id }
        return mode == .idle || autoAttempt
    }

    var recovering: Bool { autoAttempt && mode == .connecting && retryCount > 0 }

    private var shouldRetry: Bool {
        guard let computer else { return false }
        return !roster.history && !roster.pairing && foreground && reconnectAllowed && computer.automatic && !computer.paused
            && !computer.identityChanged && !listening
    }

    private func scheduleReconnect(after delay: Double? = nil) {
        retryTask?.cancel()
        guard shouldRetry, mode == .idle else { return }
        let seconds = delay ?? [2.0, 5, 10, 20, 30][min(retryCount, 4)]
        retryTask = Task { [weak self] in
            do { try await Task.sleep(nanoseconds: UInt64(seconds * 1_000_000_000)) }
            catch { return }
            guard let self, self.shouldRetry, self.mode == .idle else { return }
            self.dialSaved()
        }
    }

    private func discoveryChanged(_ peers: [DiscoveredLanPeer]) {
        let oldAddress = discoveredPeers.first { $0.id == computer?.id }?.addr
        discoveredPeers = peers
        if personalPort > 0 {
            personal("nearby", ["peers": peers.filter { !$0.fingerprint.isEmpty }.map {
                ["code": $0.fingerprint, "addr": $0.addr]
            }])
        }
        guard shouldRetry, let computer, let found = peers.first(where: { $0.id == computer.id }),
              mode != .connected else { return }
        guard computer.matches(found) else {
            if mode == .connecting && autoAttempt { cancelAttempt() }
            if mode == .idle { identityMismatch() }
            return
        }
        if mode == .connecting && autoAttempt && attemptingAddress != found.addr { cancelAttempt() }
        if mode == .idle && found.addr != oldAddress && (found.addr != attemptingAddress || retryCount == 0) {
            scheduleReconnect(after: 0.15)
        }
    }

    private func identityMismatch() {
        retryTask?.cancel()
        computer?.identityChanged = true
        connectionHint = "设备身份已变化。请核对配对码，取消配对后重新连接。"
    }

    private func dialSaved() {
        guard let computer, mode == .idle, !computer.identityChanged else { return }
        let found = discoveredPeers.first { $0.id == computer.id }
        if let found, !computer.matches(found) { identityMismatch(); return }
        dial(found?.addr ?? computer.address, id: computer.id, pin: computer.pin, automatic: true)
    }

    func retrySaved() {
        guard mode == .idle else { return }
        computer?.paused = false
        reconnectAllowed = true
        retryCount = 0
        // Keep the current Bonjour result while resolving newer announcements.
        dialSaved()
        refreshDiscovery()
    }

    func setAutoConnect(_ enabled: Bool) {
        computer?.automatic = enabled
        reconnectAllowed = enabled
        retryTask?.cancel()
        if enabled {
            computer?.paused = false
            scheduleReconnect(after: 0.2)
        } else if autoAttempt && mode == .connecting {
            cancelAttempt()
        }
    }

    func forgetComputer() {
        stopSession()
        computer = nil
        targetInput = ""
        defaults.removeObject(forKey: lastTargetKey)
        connectionHint = ""
    }

    func connect(to discovered: DiscoveredLanPeer? = nil) {
        guard mode == .idle else { return }
        let addr = (discovered?.addr ?? targetInput).trimmingCharacters(in: .whitespacesAndNewlines)
        guard !addr.isEmpty else { return }
        let found = discovered ?? discoveredPeers.first { $0.addr == addr }
        if let saved = computer, found?.id == saved.id || (found == nil && addr == saved.address) {
            if let found, !saved.matches(found) { identityMismatch(); return }
            guard !saved.identityChanged else { identityMismatch(); return }
            computer?.paused = false
            reconnectAllowed = true
            dial(addr, id: saved.id, pin: saved.pin, automatic: true)
        } else {
            // Never turn the old, address-only preference into a trusted pairing.
            reconnectAllowed = false
            dial(addr, id: found?.id ?? "", pin: found?.fingerprint ?? "", automatic: false)
        }
    }

    private func dial(_ address: String, id: String, pin: String, automatic: Bool) {
        retryTask?.cancel()
        attempt += 1
        autoAttempt = automatic
        attemptingAddress = address
        attemptStarted = Date()
        connectionHint = ""
        mode = .connecting
        targetInput = address
        advertisePersonal()
        let result = bridge.connect(targetAddr: address, expectedID: id, fingerprint: pin,
                                    attempt: attempt, allowAgent: allowAgent)
        if let error = result["error"] as? String {
            mode = .idle
            connectionHint = error
            scheduleReconnect()
        }
    }

    private func cancelAttempt() {
        attempt += 1
        retryTask?.cancel()
        bridge.stop()
        mode = .idle
        attemptStarted = nil
        autoAttempt = false
    }

    func stopSession() {
        if showsComputer { computer?.paused = true }
        reconnectAllowed = false
        listening = false
        advertisePersonal()
        cancelAttempt()
        connectionHint = ""
        legacyTable = MobileBoard()
        peer = nil
        rttMs = nil
        listenAddr = ""
        remoteScreenshot = nil
        UIApplication.shared.isIdleTimerDisabled = false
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
        let board = UIPasteboard.general
        guard !writingPasteboard, foreground, UIApplication.shared.applicationState == .active, roster.history, canShare,
              board.changeCount != pasteboardChange else { return }
        pasteboardChange = board.changeCount
        if let text = board.string, !text.isEmpty { bridge.pushClipboard(text) }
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
        if roster.history {
            if let token = roster.clipboard, personal("paste", ["token": token]) { clipboardStatus = "正在复制…" }
            return
        }
        bridge.requestRemotePaste()
        clipboardStatus = "正在从电脑复制…"
    }

    func onAppEnteredBackground() {
        foreground = false
        retryTask?.cancel()
    }

    func onAppBecameActive() {
        pasteboardChange = UIPasteboard.general.changeCount
        foreground = true
        refreshDiscovery()
        if roster.history { return }
        if mode == .connecting, let start = attemptStarted, Date().timeIntervalSince(start) > 6 {
            cancelAttempt()
        }
        if mode == .connected { bridge.checkConnection() }
        else if mode == .idle { scheduleReconnect(after: 0.8) }
        if mode == .connected, let text = UIPasteboard.general.string, !text.isEmpty, text != lastRemoteClipboard {
            bridge.pushClipboard(text)
        }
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
            if roster.history {
                guard let fileTarget else { personalMessage = "请重新选择接收设备"; return }
                personal("file", ["target": fileTarget, "path": dest.path])
                return
            }
            let res = bridge.sendFile(path: dest.path)
            if let ok = res["ok"] as? Bool, ok {
                appendLog(level: "info", message: "已将「\(url.lastPathComponent)」发送给电脑")
            } else if let err = res["error"] as? String {
                appendLog(level: "error", message: "发送文件失败: \(err)")
            }
        } catch {
            appendLog(level: "error", message: "读取所选文件失败: \(error.localizedDescription)")
        }
    }

    func takeShelfItem(_ item: ShelfParkedItem) {
        if roster.history {
            guard offerRoutes[item.payloadId] != nil else { return }
            personal("take", ["token": item.payloadId])
        } else { bridge.takeShelfItem(payloadId: item.payloadId) }
        parkedItems.removeAll { $0.payloadId == item.payloadId }
        appendLog(level: "info", message: "正在接收「\(item.summary)」...")
    }

    // MARK: - Remote Desktop Preview & Control

    func refreshRemoteScreenshot() {
        guard canPreview else {
            remoteError = "请先选择在线设备"
            return
        }
        isLoadingScreenshot = true
        remoteError = nil
        if let viewTarget, roster.history {
            screenRequest &+= 1
            if !personal("screen", ["target": viewTarget, "request": screenRequest]) { isLoadingScreenshot = false }
            return
        }
        let res = bridge.requestRemoteScreenshot(maxWidth: 1280)
        if let ok = res["ok"] as? Bool, !ok {
            isLoadingScreenshot = false
            remoteError = (res["error"] as? String) ?? "截图请求失败"
        }
    }

    func sendRemoteClick(normalizedX: CGFloat, normalizedY: CGFloat, button: UInt8 = 0, count: UInt8 = 1) {
        guard remoteLogicalWidth > 0, remoteLogicalHeight > 0 else { return }
        let x = Float(max(0, min(1, normalizedX)) * remoteLogicalWidth)
        let y = Float(max(0, min(1, normalizedY)) * remoteLogicalHeight)
        if roster.history {
            guard let viewTarget, !viewOnly, remoteScreenshot != nil else { return }
            personal("click", ["target": viewTarget, "x": x, "y": y, "button": button, "count": count])
            return
        }
        _ = bridge.remoteClick(x: x, y: y, button: button, count: count)
    }

    func sendRemoteScroll(dx: Float, dy: Float) {
        if roster.history {
            guard let viewTarget, !viewOnly, remoteScreenshot != nil else { return }
            personal("scroll", ["target": viewTarget, "dx": dx, "dy": dy])
            return
        }
        _ = bridge.remoteScroll(dx: dx, dy: dy)
    }

    func sendRemoteText() {
        let text = remoteTypeInput
        guard !text.isEmpty else { return }
        if roster.history {
            guard let viewTarget, !viewOnly, remoteScreenshot != nil else { return }
            personal("text", ["target": viewTarget, "text": text])
            remoteTypeInput = ""
            return
        }
        _ = bridge.remoteTypeText(text)
        remoteTypeInput = ""
        appendLog(level: "info", message: "已向电脑发送文本输入（\(text.count) 字）")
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
        if roster.history && !["log", "clipboard_write", "screenshot_request"].contains(type) { return }
        applyCoreEvent(type, obj)
    }

    private func applyCoreEvent(_ type: String, _ obj: [String: Any]) {
        switch type {
        case "mobile_table":
            if mode == .connected, let payload = obj["payload"] as? [String: Any] { table.apply(payload) }
        case "state":
            handleStateEvent(obj)
        case "log":
            let level = (obj["level"] as? String) ?? "info"
            let message = (obj["message"] as? String) ?? ""
            appendLog(level: level, message: message)
        case "clipboard_write":
            if let text = obj["text"] as? String {
                lastRemoteClipboard = text
                writingPasteboard = true
                UIPasteboard.general.string = text
                pasteboardChange = UIPasteboard.general.changeCount
                writingPasteboard = false
                clipboardStatus = "已写入本机剪贴板（\(text.count) 字）"
            }
        case "shelf_parked":
            let payloadId = (obj["payload_id"] as? NSNumber)?.uint64Value ?? 0
            let source = (obj["source"] as? String) ?? "peer"
            let summary = (obj["summary"] as? String) ?? "共享文件"
            let totalBytes = (obj["total_bytes"] as? NSNumber)?.uint64Value ?? 0
            let item = ShelfParkedItem(payloadId: payloadId, source: source, summary: summary, totalBytes: totalBytes)
            parkedItems.removeAll { $0.payloadId == payloadId }
            parkedItems.insert(item, at: 0)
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

    private func handleStateEvent(_ obj: [String: Any]) {
        if let generation = (obj["attempt_id"] as? NSNumber)?.int64Value {
            guard generation == attempt, !listening else { return }
        } else if !listening { return }
        let modeStr = (obj["mode"] as? String) ?? "idle"
        let next = ConnectionMode(rawValue: modeStr) ?? .idle
        if mode == .connected && next != .connected { legacyTable = MobileBoard() }
        mode = next
        if let addr = obj["listen_addr"] as? String, !addr.isEmpty {
            listenAddr = addr
        }
        rttMs = (obj["rtt_ms"] as? NSNumber)?.doubleValue

        if let peerDict = obj["peer"] as? [String: Any] {
            let disp = peerDict["display"] as? [String: Any]
            peer = ConnectedPeerInfo(
                id: (peerDict["id"] as? String) ?? "peer",
                name: (peerDict["name"] as? String) ?? "Peer",
                platform: (peerDict["platform"] as? String) ?? "Desktop",
                pixelWidth: (disp?["pixel_width"] as? Int) ?? 0,
                pixelHeight: (disp?["pixel_height"] as? Int) ?? 0,
                physicalWidthMm: (disp?["physical_width_mm"] as? Double) ?? 0,
                physicalHeightMm: (disp?["physical_height_mm"] as? Double) ?? 0
            )
            if !listening, let peer, let pin = obj["peer_pin"] as? String, pin.count == 64 {
                let automatic = computer?.id == peer.id ? (computer?.automatic ?? true) : true
                computer = SavedComputer(id: peer.id, name: peer.name, platform: peer.platform,
                                         pin: pin, address: attemptingAddress, automatic: automatic)
                defaults.set(attemptingAddress, forKey: lastTargetKey)
                retryCount = 0
                reconnectAllowed = true
                autoAttempt = false
                connectionHint = ""
                attemptStarted = nil
            }
            UIApplication.shared.isIdleTimerDisabled = true
        } else {
            peer = nil
            if mode == .idle {
                if listening { listening = false; advertisePersonal() }
                remoteScreenshot = nil
                if obj["mismatch"] as? Bool == true {
                    if autoAttempt { identityMismatch() }
                    else { connectionHint = "设备身份校验失败，请重新扫描并核对配对码。" }
                } else if shouldRetry {
                    if Date().timeIntervalSince(lastDiscoveryRefresh) > 8 {
                        lastDiscoveryRefresh = Date()
                        refreshDiscovery()
                    }
                    scheduleReconnect()
                    retryCount = min(4, retryCount + 1)
                } else if let error = obj["error"] as? String { connectionHint = error }
                UIApplication.shared.isIdleTimerDisabled = false
            }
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
    var gateway = false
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
            gateway = obj["gateway"] as? Bool ?? false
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
        if usesLocalTable { tableCommand(request) } else { bridge.mobileTable(request) }
    }

    func tableCommand(_ request: [String: Any]) {
        var body = request
        if body["action"] as? String == "post", body["request_id"] == nil { body["request_id"] = UUID().uuidString }
        if !personal("table", ["request": body]) { localTable.message = personalMessage }
    }

    func respondToTable(_ invitation: TableInvitation, accept: Bool) {
        tableCommand(["action": "respond", "token": invitation.id, "accept": accept])
    }

    func postFile(_ url: URL, circle: String, peerID: String?, temporary: Bool = false) {
        guard let peerID, tablePeer == peerID, table.circles.contains(where: { $0.first == circle }) else { return }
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
                guard tablePeer == peerID, table.circles.contains(where: { $0.first == circle }) else { return }
                if usesLocalTable { tableCommand(request) } else { bridge.mobileTable(request) }
            } catch { table.message = "读取文件失败，" + error.localizedDescription }
        }
    }
}
