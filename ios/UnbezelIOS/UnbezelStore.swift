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
        case .listening: return "监听等待接入"
        case .connecting: return "正在连接..."
        case .connected: return "已加密直连"
        }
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

@MainActor
final class UnbezelStore: ObservableObject {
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
    @Published var updateState: AppUpdateState = .idle
    @Published var showUpdateSheet: Bool = false

    let currentAppVersion: String
    let currentBuildNumber: String

    private let bridge = UnbezelCoreBridge.shared
    private let discovery = BonjourDiscovery()
    private let defaults = UserDefaults.standard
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

        self.targetInput = defaults.string(forKey: lastTargetKey) ?? ""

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
                self?.discoveredPeers = peers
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

        discovery.startBrowsing(localDeviceId: localDeviceId)
    }

    // MARK: - Connection Controls

    func startListen() {
        guard mode == .idle else { return }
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
        } else if let err = res["error"] as? String {
            appendLog(level: "error", message: "启动监听失败: \(err)")
        }
    }

    func connect(to rawAddr: String? = nil) {
        let addr = (rawAddr ?? targetInput).trimmingCharacters(in: .whitespacesAndNewlines)
        guard !addr.isEmpty else {
            appendLog(level: "warn", message: "请先输入电脑的 IP:端口，或从上方发现列表点击连接")
            return
        }
        targetInput = addr
        defaults.set(addr, forKey: lastTargetKey)
        discovery.stopAdvertising()

        let res = bridge.connect(targetAddr: addr, side: "bottom", allowAgent: allowAgent)
        if let ok = res["ok"] as? Bool, !ok, let err = res["error"] as? String {
            appendLog(level: "error", message: "连接失败: \(err)")
        }
    }

    func stopSession() {
        discovery.stopAdvertising()
        bridge.stop()
        mode = .idle
        peer = nil
        rttMs = nil
        listenAddr = ""
        remoteScreenshot = nil
        UIApplication.shared.isIdleTimerDisabled = false
    }

    func refreshDiscovery() {
        lanIp = bridge.detectLanIp() ?? lanIp
        discovery.refresh()
    }

    func updateAllowAgent(_ newValue: Bool) {
        allowAgent = newValue
        bridge.setAllowAgent(newValue)
    }

    // MARK: - Clipboard

    func pushLocalClipboard() {
        guard let text = UIPasteboard.general.string, !text.isEmpty else {
            clipboardStatus = "本机剪贴板为空（仅支持文本）"
            appendLog(level: "warn", message: "本机系统剪贴板暂无文本内容")
            return
        }
        bridge.pushClipboard(text)
        clipboardStatus = "已推送本机剪贴板（\(text.count) 字）"
        appendLog(level: "ok", message: "已推送本机剪贴板（\(text.count) 字）")
    }

    func pullRemoteClipboard() {
        bridge.requestRemotePaste()
        clipboardStatus = "正在从对端拉取最新剪贴板..."
    }

    func onAppBecameActive() {
        lanIp = bridge.detectLanIp() ?? lanIp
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
            try FileManager.default.createDirectory(at: stagingDir, withIntermediateDirectories: true)
            let dest = stagingDir.appendingPathComponent(url.lastPathComponent)
            if FileManager.default.fileExists(atPath: dest.path) {
                try FileManager.default.removeItem(at: dest)
            }
            try FileManager.default.copyItem(at: url, to: dest)
            let res = bridge.sendFile(path: dest.path)
            if let ok = res["ok"] as? Bool, ok {
                appendLog(level: "info", message: "已将「\(url.lastPathComponent)」放入空间托盘发送给对端")
            } else if let err = res["error"] as? String {
                appendLog(level: "error", message: "发送文件失败: \(err)")
            }
        } catch {
            appendLog(level: "error", message: "读取所选文件失败: \(error.localizedDescription)")
        }
    }

    func takeShelfItem(_ item: ShelfParkedItem) {
        bridge.takeShelfItem(payloadId: item.payloadId)
        parkedItems.removeAll { $0.payloadId == item.payloadId }
        appendLog(level: "info", message: "正在接收「\(item.summary)」...")
    }

    // MARK: - Remote Desktop Preview & Control

    func refreshRemoteScreenshot() {
        guard mode == .connected else {
            remoteError = "请先连接到 Mac 或 Windows"
            return
        }
        isLoadingScreenshot = true
        remoteError = nil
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
        _ = bridge.remoteClick(x: x, y: y, button: button, count: count)
    }

    func sendRemoteScroll(dx: Float, dy: Float) {
        _ = bridge.remoteScroll(dx: dx, dy: dy)
    }

    func sendRemoteText() {
        let text = remoteTypeInput
        guard !text.isEmpty else { return }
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

    private func scheduleInitialUpdateCheck() {
        guard !hasAutoCheckedUpdate else { return }
        hasAutoCheckedUpdate = true
        Task { [weak self] in
            try? await Task.sleep(nanoseconds: 1_500_000_000)
            await self?.checkForUpdates(manual: false)
        }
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

            let latestVersion = Self.normalizeVersion(rawVersion)
            let pubDate = (obj["pub_date"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let notes = (obj["notes"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""

            if !latestVersion.isEmpty && Self.isNewerVersion(latestVersion, than: currentAppVersion) {
                let release = AppReleaseInfo(version: latestVersion, pubDate: pubDate, notes: notes)
                updateState = .available(release)
                appendLog(level: "info", message: "发现新版本 v\(latestVersion)（当前 v\(currentAppVersion)）")

                let skipped = defaults.string(forKey: skippedUpdateVersionKey).map(Self.normalizeVersion)
                if manual || skipped != latestVersion {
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

        switch type {
        case "state":
            handleStateEvent(obj)
        case "log":
            let level = (obj["level"] as? String) ?? "info"
            let message = (obj["message"] as? String) ?? ""
            appendLog(level: level, message: message)
        case "clipboard_write":
            if let text = obj["text"] as? String {
                lastRemoteClipboard = text
                UIPasteboard.general.string = text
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
        let modeStr = (obj["mode"] as? String) ?? "idle"
        mode = ConnectionMode(rawValue: modeStr) ?? .idle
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
            UIApplication.shared.isIdleTimerDisabled = true
        } else {
            peer = nil
            if mode == .idle {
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
        guard let urls = try? FileManager.default.contentsOfDirectory(
            at: inboxDirURL,
            includingPropertiesForKeys: [.fileSizeKey, .contentModificationDateKey],
            options: [.skipsHiddenFiles]
        ) else { return }

        let items = urls.compactMap { url -> ReceivedShelfFile? in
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
