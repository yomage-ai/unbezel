import AppIntents
import Foundation
import UniformTypeIdentifiers

@available(iOS 16.0, *)
enum DesktopClipboardPreference: String, AppEnum {
    case auto
    case image
    case text

    static var typeDisplayRepresentation: TypeDisplayRepresentation = "内容类型"
    static var caseDisplayRepresentations: [DesktopClipboardPreference: DisplayRepresentation] = [
        .auto: "自动（图片优先）",
        .image: "仅图片（截图）",
        .text: "仅文本",
    ]
}

enum DesktopClipboardPullOutcome: Sendable {
    case fetchedImage(data: Data, mimeType: String, sourceName: String)
    case fetchedText(text: String, sourceName: String)
    case unchanged(sourceName: String)
    case empty
    case tooLarge(byteLen: UInt64, sourceName: String)
    case denied(sourceName: String)
    case offline
    case blocked
    case failed(String)
}

enum DesktopClipboardPullRunner {
    private static let digestsDefaultsKey = "unbezel.ios.desktop_clipboard_digests_v1"
    private static let maxStoredPeers = 32
    private static let defaultMaxBytes: UInt64 = 16 * 1024 * 1024

    private static func currentTimeLabel() -> String {
        let df = DateFormatter()
        df.locale = Locale(identifier: "en_US_POSIX")
        df.dateFormat = "HH:mm"
        return df.string(from: Date())
    }

    static func outputCacheDirectory() -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("unbezel-clipboard-pull", isDirectory: true)
    }

    static func loadKnownDigests() -> [String: String] {
        UserDefaults.standard.dictionary(forKey: digestsDefaultsKey) as? [String: String] ?? [:]
    }

    static func saveDigest(_ digest: String, forFingerprint fp: String) {
        let cleanFp = fp.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let cleanDigest = digest.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !cleanFp.isEmpty, !cleanDigest.isEmpty else { return }
        var map = loadKnownDigests()
        map[cleanFp] = cleanDigest
        if map.count > maxStoredPeers {
            let excess = map.count - maxStoredPeers
            for key in map.keys.sorted().prefix(excess) where key != cleanFp {
                map.removeValue(forKey: key)
            }
        }
        UserDefaults.standard.set(map, forKey: digestsDefaultsKey)
    }

    static func clearKnownDigests() {
        UserDefaults.standard.removeObject(forKey: digestsDefaultsKey)
    }

    static func utType(forMime mimeType: String) -> UTType {
        switch mimeType.lowercased() {
        case "image/png":
            return .png
        case "image/jpeg":
            return .jpeg
        case "image/webp":
            return .webP
        case "image/gif":
            return .gif
        default:
            return .utf8PlainText
        }
    }

    static func filename(forMime mimeType: String) -> String {
        switch mimeType.lowercased() {
        case "image/png":
            return "unbezel-clipboard.png"
        case "image/jpeg":
            return "unbezel-clipboard.jpg"
        case "image/webp":
            return "unbezel-clipboard.webp"
        case "image/gif":
            return "unbezel-clipboard.gif"
        default:
            return "unbezel-clipboard.txt"
        }
    }

    private static func formatByteCount(_ bytes: UInt64) -> String {
        if bytes >= 1024 * 1024 {
            return String(format: "%.1f MB", Double(bytes) / (1024.0 * 1024.0))
        }
        if bytes >= 1024 {
            return "\(max(1, bytes / 1024)) KB"
        }
        return "\(bytes) B"
    }

    private static func recordPrivacySafeSummary(_ summary: String) {
        UserDefaults.standard.set(summary, forKey: UnbezelStore.lastDesktopClipboardPullSummaryKey)
    }

    private static func cleanupStaleTempFiles(in dir: URL) {
        guard let urls = try? FileManager.default.contentsOfDirectory(
            at: dir,
            includingPropertiesForKeys: [.contentModificationDateKey],
            options: [.skipsHiddenFiles]
        ) else {
            return
        }
        let cutoff = Date().addingTimeInterval(-300)
        for url in urls {
            let vals = try? url.resourceValues(forKeys: [.contentModificationDateKey])
            if let modified = vals?.contentModificationDate, modified < cutoff {
                try? FileManager.default.removeItem(at: url)
            }
        }
    }

    static func fetch(
        preference: String,
        onlyIfNewer: Bool,
        targetDevice: String?
    ) async -> DesktopClipboardPullOutcome {
        let identity = await MainActor.run { UnbezelStore.resolvedDeviceIdentity() }
        let outDir = outputCacheDirectory()
        cleanupStaleTempFiles(in: outDir)
        let knownDigests = onlyIfNewer ? loadKnownDigests() : [:]
        let cleanTarget = targetDevice?.trimmingCharacters(in: .whitespacesAndNewlines)
        let targetArg = (cleanTarget?.isEmpty == false) ? cleanTarget : nil

        // 1. Fast path: live engine connections (if active) + cached desktop LAN addresses.
        let first = await Task.detached(priority: .userInitiated) {
            UnbezelCoreBridge.shared.fetchDesktopClipboardOneshot(
                inboxDir: identity.inboxDir,
                outputDir: outDir.path,
                deviceId: identity.deviceId,
                deviceName: identity.deviceName,
                preference: preference,
                knownDigests: knownDigests,
                targetQuery: targetArg,
                nearby: [],
                excludeFps: [],
                maxBytes: defaultMaxBytes,
                timeoutMs: 2500
            )
        }.value

        var finalOutcome = first

        // 2. Fallback path: if unresolved desktop peers remain (e.g. a second desktop restarted on
        // a new port/IP and may hold a fresher screenshot), run a brief Bonjour browse and dial
        // ONLY peers not already reached or holding a healthy live connection.
        if first.ok, !first.blocked, first.remaining > 0 {
            let discovered = await unbezelQuickBonjourScan(
                localDeviceId: identity.deviceId,
                durationNs: 900_000_000
            )
            if !discovered.isEmpty {
                let skipFps = Array(Set(first.respondedFps + first.liveFps))
                let second = await Task.detached(priority: .userInitiated) {
                    UnbezelCoreBridge.shared.fetchDesktopClipboardOneshot(
                        inboxDir: identity.inboxDir,
                        outputDir: outDir.path,
                        deviceId: identity.deviceId,
                        deviceName: identity.deviceName,
                        preference: preference,
                        knownDigests: knownDigests,
                        targetQuery: targetArg,
                        nearby: discovered,
                        excludeFps: skipFps,
                        maxBytes: defaultMaxBytes,
                        timeoutMs: 3000
                    )
                }.value
                if second.blocked || second.status == "blocked" {
                    // Blocked is terminal: discard any earlier pass image and never persist digest.
                    cleanupTempFile(finalOutcome.filePath)
                    cleanupTempFile(second.filePath)
                    return .blocked
                }
                if second.ok {
                    if isBetterOutcome(second, than: finalOutcome) {
                        cleanupTempFile(finalOutcome.filePath)
                        finalOutcome = second
                    } else {
                        cleanupTempFile(second.filePath)
                    }
                } else {
                    cleanupTempFile(second.filePath)
                }
            }
        }

        return materialize(finalOutcome)
    }

    private static func cleanupTempFile(_ path: String?) {
        guard let path, !path.isEmpty else { return }
        try? FileManager.default.removeItem(atPath: path)
    }

    private struct ContentFreshnessRank: Comparable {
        let ageUnknown: UInt8
        let copiedAtMs: Int64
        let preferUnchanged: UInt8
        let isNotImage: UInt8
        let fp: String

        static func < (lhs: Self, rhs: Self) -> Bool {
            if lhs.ageUnknown != rhs.ageUnknown { return lhs.ageUnknown < rhs.ageUnknown }
            // Larger `copiedAtMs` means a more recent desktop copy (fresher -> smaller rank).
            if lhs.copiedAtMs != rhs.copiedAtMs { return lhs.copiedAtMs > rhs.copiedAtMs }
            if lhs.preferUnchanged != rhs.preferUnchanged { return lhs.preferUnchanged < rhs.preferUnchanged }
            if lhs.isNotImage != rhs.isNotImage { return lhs.isNotImage < rhs.isNotImage }
            return lhs.fp < rhs.fp
        }
    }

    private static func contentRank(
        _ raw: UnbezelCoreBridge.DesktopClipboardFetchOutcome
    ) -> ContentFreshnessRank? {
        guard raw.status == "fetched" || raw.status == "unchanged" else {
            return nil
        }
        let ageUnknown: UInt8 = raw.ageMs == nil ? 1 : 0
        let copiedAtMs: Int64
        if let ageMs = raw.ageMs {
            copiedAtMs = Int64((raw.observedUptimeMs - Double(ageMs)).rounded())
        } else {
            copiedAtMs = Int64.min
        }
        let preferUnchanged: UInt8 = raw.status == "unchanged" ? 0 : 1
        let isNotImage: UInt8 = raw.kind == "image" ? 0 : 1
        let fp = (raw.sourceFp ?? "").lowercased()
        return ContentFreshnessRank(
            ageUnknown: ageUnknown,
            copiedAtMs: copiedAtMs,
            preferUnchanged: preferUnchanged,
            isNotImage: isNotImage,
            fp: fp
        )
    }

    private static func nonContentPriority(_ status: String) -> Int {
        switch status {
        case "too_large": return 4
        case "denied": return 3
        case "empty": return 2
        case "offline": return 1
        default: return 0
        }
    }

    private static func isBetterOutcome(
        _ candidate: UnbezelCoreBridge.DesktopClipboardFetchOutcome,
        than current: UnbezelCoreBridge.DesktopClipboardFetchOutcome
    ) -> Bool {
        if candidate.blocked || candidate.status == "blocked" {
            return true
        }
        if current.blocked || current.status == "blocked" {
            return false
        }
        switch (contentRank(current), contentRank(candidate)) {
        case let (.some(r1), .some(r2)):
            return r2 < r1
        case (.some, .none):
            return false
        case (.none, .some):
            return true
        case (.none, .none):
            return nonContentPriority(candidate.status) > nonContentPriority(current.status)
        }
    }

    private static func materialize(
        _ raw: UnbezelCoreBridge.DesktopClipboardFetchOutcome
    ) -> DesktopClipboardPullOutcome {
        guard raw.ok else {
            cleanupTempFile(raw.filePath)
            return .failed(raw.error ?? "获取电脑剪贴板失败")
        }
        let sourceName = (raw.sourceName?.isEmpty == false) ? raw.sourceName! : "电脑"
        switch raw.status {
        case "fetched":
            let nowLabel = currentTimeLabel()
            if raw.kind == "image", let path = raw.filePath, !path.isEmpty {
                let fileURL = URL(fileURLWithPath: path)
                defer { try? FileManager.default.removeItem(at: fileURL) }
                guard let data = try? Data(contentsOf: fileURL), !data.isEmpty else {
                    return .failed("读取桌面图片缓存失败")
                }
                if let fp = raw.sourceFp, let digest = raw.digest {
                    saveDigest(digest, forFingerprint: fp)
                }
                let mime = raw.mimeType ?? "image/png"
                let sizeLabel = formatByteCount(UInt64(data.count))
                recordPrivacySafeSummary("最近同步：\(nowLabel) · 来自 \(sourceName)（图片 \(sizeLabel)）")
                return .fetchedImage(data: data, mimeType: mime, sourceName: sourceName)
            }
            if let text = raw.text, !text.isEmpty {
                if let fp = raw.sourceFp, let digest = raw.digest {
                    saveDigest(digest, forFingerprint: fp)
                }
                // Never persist verbatim clipboard text in UserDefaults.
                recordPrivacySafeSummary("最近同步：\(nowLabel) · 来自 \(sourceName)（文本 \(text.count) 字）")
                return .fetchedText(text: text, sourceName: sourceName)
            }
            return .empty
        case "unchanged":
            return .unchanged(sourceName: sourceName)
        case "too_large":
            return .tooLarge(byteLen: raw.byteLen, sourceName: sourceName)
        case "denied":
            return .denied(sourceName: sourceName)
        case "empty":
            return .empty
        case "blocked":
            return .blocked
        default:
            return .offline
        }
    }
}

@available(iOS 16.0, *)
struct FetchDesktopClipboardIntent: AppIntent {
    static var title: LocalizedStringResource = "获取电脑剪贴板"
    static var description = IntentDescription(
        "从局域网内在线的「我的设备」获取最新桌面剪贴板（支持飞书/微信截图与文本）。配合快捷指令「如果 有任何值 → 拷贝到剪贴板（仅本机）」即可在微信、飞书内无感粘贴。",
        categoryName: "剪贴板",
        searchKeywords: ["剪贴板", "截图", "图片", "粘贴", "桌面", "电脑", "微信", "飞书", "Clipboard", "Unbezel"]
    )
    static var openAppWhenRun: Bool = false

    @Parameter(
        title: "内容类型",
        description: "默认优先获取桌面截图图片，无图片时获取纯文本。",
        default: .auto
    )
    var preference: DesktopClipboardPreference

    @Parameter(
        title: "仅获取新内容",
        description: "开启后仅当电脑剪贴板出现新内容时返回结果，适合绑定「打开微信/飞书时」自动化而不覆盖手机原有剪贴板。",
        default: true
    )
    var onlyIfNewer: Bool

    @Parameter(
        title: "指定电脑（可选）",
        description: "留空时自动从个人空间内最近复制过内容的在线电脑获取。",
        default: nil
    )
    var targetDevice: String?

    static var parameterSummary: some ParameterSummary {
        Summary("获取电脑剪贴板（\(\.$preference)）") {
            \.$onlyIfNewer
            \.$targetDevice
        }
    }

    func perform() async throws -> some IntentResult & ReturnsValue<IntentFile?> {
        let outcome = await DesktopClipboardPullRunner.fetch(
            preference: preference.rawValue,
            onlyIfNewer: onlyIfNewer,
            targetDevice: targetDevice
        )
        switch outcome {
        case let .fetchedImage(data, mimeType, _):
            let file = IntentFile(
                data: data,
                filename: DesktopClipboardPullRunner.filename(forMime: mimeType),
                type: DesktopClipboardPullRunner.utType(forMime: mimeType)
            )
            return .result(value: file)
        case let .fetchedText(text, _):
            let file = IntentFile(
                data: Data(text.utf8),
                filename: "unbezel-clipboard.txt",
                type: .utf8PlainText
            )
            return .result(value: file)
        case .unchanged, .empty, .tooLarge, .denied, .offline, .blocked, .failed:
            return .result(value: nil)
        }
    }
}
