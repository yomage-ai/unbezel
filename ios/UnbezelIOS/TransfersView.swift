import SwiftUI

/// Same order as the desktop: files waiting for a decision, the clipboard, then what has arrived.
struct TransfersView: View {
    @EnvironmentObject private var store: UnbezelStore

    private var clip: ClipboardUiSnapshot { store.snapshot.clipboard }
    private var files: FilesUiSnapshot { store.snapshot.files }

    var body: some View {
        ScrollView {
            VStack(spacing: 12) {
                if !files.parkedItems.isEmpty { parkedCard }
                clipboardCard
                receivedCard
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 8)
            .frame(maxWidth: 720)
            .frame(maxWidth: .infinity)
        }
        .background(UnbezelPalette.page)
        .navigationTitle("传输记录")
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) { SettingsLink() }
        }
    }

    private var parkedCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 8) {
                Text("待接收").font(.headline)
                Text("\(files.parkedItems.count) 项").font(.caption).foregroundStyle(UnbezelPalette.secondary)
            }
            ForEach(files.parkedItems) { item in
                HStack(spacing: 12) {
                    IconBadge(icon: "doc")
                    VStack(alignment: .leading, spacing: 2) {
                        Text(item.summary).font(.subheadline.weight(.semibold)).lineLimit(2)
                        Text(item.subtitle)
                            .font(.caption)
                            .foregroundStyle(failed(item) ? UnbezelPalette.error : UnbezelPalette.secondary)
                    }
                    Spacer(minLength: 0)
                }
                Button {
                    if item.expired {
                        store.dispatchAction("dismiss_shelf", ["payload_id": item.payloadId])
                    } else {
                        store.takeShelfItem(item)
                    }
                } label: {
                    if item.expired {
                        Text(item.actionLabel)
                    } else {
                        Label(item.actionLabel, systemImage: "arrow.down")
                    }
                }
                .buttonStyle(ActionButtonStyle(primary: !item.expired))
                .disabled(!item.canAct)
            }
        }
        .unbezelCard(border: unbezelCobalt)
    }

    private func failed(_ item: ParkedShelfUi) -> Bool {
        item.expired || !(item.error ?? "").isEmpty
    }

    private var clipboardCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 12) {
                IconBadge(icon: "doc.on.clipboard", tint: UnbezelPalette.ok, fill: UnbezelPalette.okSoft)
                VStack(alignment: .leading, spacing: 2) {
                    Text("剪贴板").font(.headline)
                    Text(clip.statusText)
                        .font(.caption)
                        .foregroundStyle(clip.canShare ? UnbezelPalette.ok : UnbezelPalette.secondary)
                }
            }
            if !clip.lastRemoteText.isEmpty {
                Text(clip.lastRemoteText)
                    .font(.subheadline)
                    .lineLimit(4)
                    .textSelection(.enabled)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(UnbezelPalette.muted, in: RoundedRectangle(cornerRadius: 10))
            }
            HStack(spacing: 8) {
                Button { store.pushLocalClipboard() } label: { Label("共享到设备", systemImage: "arrow.up") }
                    .disabled(!clip.canShare)
                Button { store.pullRemoteClipboard() } label: { Label("复制到本机", systemImage: "doc.on.doc") }
                    .disabled(!clip.canPullText)
            }
            .buttonStyle(ActionButtonStyle())
        }
        .unbezelCard()
    }

    private var receivedCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("已接收").font(.headline)
            Text(files.receivedFiles.isEmpty
                ? "收到的文件会显示在这里"
                : "在「文件」中打开本机的 Unbezel → UnbezelInbox 文件夹。")
                .font(files.receivedFiles.isEmpty ? .subheadline : .caption)
                .foregroundStyle(UnbezelPalette.secondary)
            ForEach(files.receivedFiles) { file in
                HStack(spacing: 12) {
                    IconBadge(icon: ImageFiles.isImage(file.fileURL) ? "photo" : "doc")
                    VStack(alignment: .leading, spacing: 2) {
                        Text(file.name).font(.subheadline.weight(.semibold)).lineLimit(1).truncationMode(.middle)
                        Text(file.timeText.isEmpty ? file.sizeText : "\(file.sizeText) · \(file.timeText)")
                            .font(.caption)
                            .foregroundStyle(UnbezelPalette.secondary)
                    }
                    Spacer(minLength: 0)
                    ShareLink(item: file.fileURL) {
                        Image(systemName: "square.and.arrow.up")
                            .foregroundStyle(UnbezelPalette.secondary)
                            .frame(width: 44, height: 44)
                            .contentShape(Rectangle())
                    }
                    .accessibilityLabel("分享 \(file.name)")
                }
            }
        }
        .unbezelCard()
    }
}
