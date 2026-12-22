import SwiftUI
import UIKit
import UniformTypeIdentifiers

/// Collects what another app shares and leaves it for Unbezel to publish.
final class ShareViewController: UIViewController {
    override func viewDidLoad() {
        super.viewDidLoad()
        let items = (extensionContext?.inputItems as? [NSExtensionItem]) ?? []
        let root = ShareForm(
            outbox: ShareOutbox(),
            content: SharedContent(items: items),
            onCancel: { [weak self] in
                self?.extensionContext?.cancelRequest(withError: CocoaError(.userCancelled))
            },
            onDone: { [weak self] in
                self?.extensionContext?.completeRequest(returningItems: nil)
            }
        )
        let host = UIHostingController(rootView: root)
        addChild(host)
        host.view.frame = view.bounds
        host.view.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        view.addSubview(host.view)
        host.didMove(toParent: self)
    }
}

/// Files win over text: apps often attach a caption or a page title next to the actual file.
struct SharedContent {
    let files: [NSItemProvider]
    let link: NSItemProvider?
    let text: NSItemProvider?
    let caption: String

    init(items: [NSExtensionItem]) {
        let providers = items.flatMap { $0.attachments ?? [] }
        files = providers.filter { Self.fileType(of: $0) != nil }
        link = providers.first { $0.hasItemConformingToTypeIdentifier(UTType.url.identifier) && Self.fileType(of: $0) == nil }
        text = providers.first { $0.hasItemConformingToTypeIdentifier(UTType.plainText.identifier) && Self.fileType(of: $0) == nil }
        caption = items.compactMap { $0.attributedContentText?.string }.joined(separator: "\n")
    }

    /// Plain text and web links are notes unless they come from a file.
    static func fileType(of provider: NSItemProvider) -> String? {
        let types = provider.registeredTypeIdentifiers.compactMap { UTType($0) }
        let isFile = types.contains { $0.conforms(to: .fileURL) }
        return types.first { type in
            type.conforms(to: .data) && !type.conforms(to: .url) && (isFile || !type.conforms(to: .text))
        }?.identifier
    }

    var summary: String {
        if files.count > 1 { return "\(files.count) 个文件" }
        if let file = files.first { return file.suggestedName ?? "1 个文件" }
        return link == nil ? "文字" : "链接"
    }

    func store(for circle: String, in outbox: ShareOutbox) async throws {
        let directory = try outbox.makeEntryDirectory()
        do {
            var names: [String] = []
            var note: String?
            if files.isEmpty {
                note = try await loadNote()
                guard note != nil else { throw CocoaError(.fileReadUnknown) }
            } else {
                var unique = UniqueFileNames()
                for provider in files {
                    guard let type = Self.fileType(of: provider) else { continue }
                    let received = try await Self.copyFile(from: provider, type: type, into: directory)
                    let name = unique.next(received.name)
                    try FileManager.default.moveItem(at: received.url, to: directory.appendingPathComponent(name))
                    names.append(name)
                }
            }
            try outbox.commit(.init(circle: circle, text: note, files: names), in: directory)
        } catch {
            outbox.remove(directory)
            throw error
        }
    }

    private func loadNote() async throws -> String? {
        if let link, let url = try await link.loadItem(forTypeIdentifier: UTType.url.identifier) as? URL {
            return url.absoluteString
        }
        if let text {
            let item = try await text.loadItem(forTypeIdentifier: UTType.plainText.identifier)
            if let string = item as? String { return string }
            if let data = item as? Data { return String(data: data, encoding: .utf8) }
        }
        return caption.isEmpty ? nil : caption
    }

    /// The provider deletes its file when the handler returns, so it is copied inside.
    private static func copyFile(
        from provider: NSItemProvider,
        type: String,
        into directory: URL
    ) async throws -> (url: URL, name: String) {
        try await withCheckedThrowingContinuation { continuation in
            _ = provider.loadFileRepresentation(forTypeIdentifier: type) { url, error in
                guard let url else {
                    return continuation.resume(throwing: error ?? CocoaError(.fileReadUnknown))
                }
                let copy = directory.appendingPathComponent(".\(UUID().uuidString)")
                do {
                    try FileManager.default.copyItem(at: url, to: copy)
                    continuation.resume(returning: (copy, url.lastPathComponent))
                } catch {
                    continuation.resume(throwing: error)
                }
            }
        }
    }
}

private struct ShareForm: View {
    let outbox: ShareOutbox?
    let content: SharedContent
    let onCancel: () -> Void
    let onDone: () -> Void

    @State private var tables: ShareOutbox.Tables?
    @State private var target = ""
    @State private var stage = Stage.choosing

    private enum Stage: Equatable {
        case choosing, saving, saved
        case failed(String)
    }

    private var items: [ShareOutbox.Table] { tables?.items ?? [] }

    var body: some View {
        NavigationStack {
            Form {
                if stage == .saved {
                    Label("已保存。打开 Unbezel 后会放到茶几。", systemImage: "checkmark.circle.fill")
                } else if items.isEmpty {
                    Text("还没有茶几。先打开 Unbezel 新建一张，再回来分享。")
                } else {
                    Section(content.summary) {
                        Picker("茶几", selection: $target) {
                            ForEach(items) { Text($0.title).tag($0.id) }
                        }
                        .pickerStyle(.inline)
                        .labelsHidden()
                    }
                    if case .failed(let message) = stage {
                        Text(message).foregroundStyle(.red)
                    }
                }
            }
            .disabled(stage == .saving)
            .navigationTitle("放到共享茶几")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    if stage != .saved { Button("取消", action: onCancel).disabled(stage == .saving) }
                }
                ToolbarItem(placement: .confirmationAction) {
                    if stage == .saving {
                        ProgressView()
                    } else if stage == .saved {
                        Button("完成", action: onDone)
                    } else {
                        Button("放入", action: save).disabled(target.isEmpty)
                    }
                }
            }
        }
        .onAppear {
            tables = outbox?.readTables()
            target = items.first { $0.id == tables?.active }?.id ?? items.first?.id ?? ""
        }
    }

    private func save() {
        guard let outbox else { return }
        stage = .saving
        Task { @MainActor in
            do {
                try await content.store(for: target, in: outbox)
                stage = .saved
            } catch {
                stage = .failed("读取内容失败，请重新分享")
            }
        }
    }
}
