import Photos
import QuickLook
import SwiftUI
import UIKit

/// Asks for a card's file to be shown. Without `file`, the first one is used once it is available.
struct OpenRequest: Equatable {
    let key: String
    var file: URL?
}

/// Shows the requested file in the system preview, waiting for the original if it is still arriving.
struct OpensTableFiles: ViewModifier {
    let cards: [TableCardUi]
    @Binding var request: OpenRequest?
    @State private var shown: URL?
    @State private var siblings: [URL] = []

    init(cards: [TableCardUi], request: Binding<OpenRequest?>) {
        self.cards = cards
        _request = request
    }

    private var card: TableCardUi? { cards.first { $0.key == request?.key } }
    private var ready: URL? { card.flatMap { request?.file ?? $0.fileURLs.first } }

    func body(content: Content) -> some View {
        content
            .quickLookPreview($shown, in: siblings)
            .onChange(of: ready) { url in
                guard let url else { return }
                siblings = card?.fileURLs ?? [url]
                shown = url
                request = nil
            }
            .onChange(of: card?.failed) { failed in
                if failed == true { request = nil }
            }
    }
}

/// Full-screen view of one card. Swipe sideways for the others, in table order.
struct TableCardViewer: View {
    @EnvironmentObject private var store: UnbezelStore
    @Environment(\.dismiss) private var dismiss
    @Environment(\.openURL) private var openURL
    @State private var key: String
    @State private var opening: OpenRequest?
    @State private var recalling = false

    init(key: String) { _key = State(initialValue: key) }

    private var cards: [TableCardUi] { store.snapshot.table.cards }
    private var card: TableCardUi? { cards.first { $0.key == key } }

    var body: some View {
        NavigationStack {
            Group {
                if let card {
                    VStack(spacing: 0) {
                        TabView(selection: $key) {
                            ForEach(cards) { item in
                                TableCardPage(card: item, preview: store.tablePreviews[item.key]) { file in
                                    opening = OpenRequest(key: item.key, file: file)
                                }
                                .tag(item.key)
                            }
                        }
                        .tabViewStyle(.page(indexDisplayMode: .never))
                        actions(card)
                    }
                    .navigationTitle(card.name)
                } else {
                    Text("该内容已撤回").foregroundStyle(.secondary)
                }
            }
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("完成") { dismiss() } }
                if let card, card.mine {
                    ToolbarItem(placement: .destructiveAction) {
                        Button("撤回", role: .destructive) { recalling = true }
                    }
                }
            }
            .confirmationDialog("撤回这条内容？", isPresented: $recalling, titleVisibility: .visible) {
                Button("撤回", role: .destructive) {
                    guard let card else { return }
                    store.dispatchAction("table_recall_card", ["circle": card.circle, "key": card.key])
                    dismiss()
                }
            }
        }
        .tint(unbezelCobalt)
        .modifier(OpensTableFiles(cards: cards, request: $opening))
        // Showing a picture is the request to see it. Larger files wait for an explicit tap.
        .task(id: key) {
            if let card, card.autoFetch { store.takeTableCard(card) }
        }
    }

    @ViewBuilder
    private func actions(_ card: TableCardUi) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(card.metaText).font(.footnote).foregroundStyle(.secondary).lineLimit(1)
            if let fraction = card.fraction {
                ProgressView(value: min(max(fraction, 0), 1))
                Text(card.progressText ?? "").font(.caption2).monospacedDigit().foregroundStyle(.secondary)
            } else if card.offline {
                Text(card.statusLabel).font(.footnote).foregroundStyle(.secondary)
            }
            HStack(spacing: 10) {
                if card.kind == "link", let url = URL(string: card.link) {
                    Button("打开链接") { openURL(url) }.buttonStyle(.borderedProminent)
                    Button("复制") { store.copyTableText(card) }.buttonStyle(.bordered)
                } else if card.isText {
                    Button("复制") { store.copyTableText(card) }.buttonStyle(.borderedProminent)
                } else if !card.files.isEmpty {
                    ShareLink(items: card.fileURLs) { Label("分享", systemImage: "square.and.arrow.up") }
                        .buttonStyle(.borderedProminent)
                    if card.files.count == 1 {
                        Button("预览") { opening = OpenRequest(key: card.key) }.buttonStyle(.bordered)
                    }
                    if card.fileURLs.contains(where: ImageFiles.isImage) {
                        Button("存到相册") { saveImages(card) }.buttonStyle(.bordered)
                    }
                } else if !card.offline, card.fraction == nil {
                    Button(card.primaryActionLabel) {
                        if card.mine, card.kind == "file" { opening = OpenRequest(key: card.key) }
                        store.takeTableCard(card)
                    }
                    .buttonStyle(.borderedProminent)
                }
            }
            .controlSize(.large)
            if !store.snapshot.table.message.isEmpty {
                Text(store.snapshot.table.message).font(.footnote)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding()
        .background(.bar)
    }

    private func saveImages(_ card: TableCardUi) {
        Task {
            let access = await PHPhotoLibrary.requestAuthorization(for: .addOnly)
            var message = "请在系统设置中允许添加照片"
            if access == .authorized || access == .limited {
                let images = card.fileURLs.filter(ImageFiles.isImage)
                do {
                    try await PHPhotoLibrary.shared().performChanges {
                        for url in images { PHAssetChangeRequest.creationRequestForAssetFromImage(atFileURL: url) }
                    }
                    message = "已保存到相册"
                } catch {
                    message = "保存失败，可用分享菜单另存"
                }
            }
            store.dispatchAction("table_set_message", ["circle": card.circle, "message": message])
        }
    }
}

private struct TableCardPage: View {
    let card: TableCardUi
    let preview: UIImage?
    let onOpen: (URL) -> Void

    var body: some View {
        if card.isText {
            ScrollView {
                Text(card.text)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding()
            }
        } else if card.files.count > 1 {
            ScrollView {
                LazyVStack(spacing: 10) {
                    ForEach(card.fileURLs, id: \.self) { url in fileRow(url) }
                }
                .padding()
            }
        } else if let url = card.fileURLs.first, ImageFiles.isImage(url) {
            DecodedImage(url: url, maxSide: 2560, placeholder: preview) { ZoomableImage(image: $0) }
        } else if let preview {
            Image(uiImage: preview).resizable().scaledToFit()
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            VStack(spacing: 14) {
                Image(systemName: card.kindIcon).font(.system(size: 56)).foregroundStyle(unbezelCobalt)
                if !card.note.isEmpty { Text(card.note).foregroundStyle(.secondary) }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private func fileRow(_ url: URL) -> some View {
        Button { onOpen(url) } label: {
            VStack(alignment: .leading, spacing: 0) {
                if ImageFiles.isImage(url) {
                    DecodedImage(url: url, maxSide: 1080, placeholder: nil) {
                        Image(uiImage: $0).resizable().scaledToFit()
                    }
                }
                Label(url.lastPathComponent, systemImage: "doc")
                    .lineLimit(1)
                    .padding(.horizontal, 12)
                    .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
            }
            .background(Color(.secondarySystemGroupedBackground))
            .clipShape(RoundedRectangle(cornerRadius: 12))
        }
        .buttonStyle(.plain)
    }
}

/// Decodes off the main thread and shows `placeholder` until the picture is ready.
private struct DecodedImage<Content: View>: View {
    let url: URL
    let maxSide: Int
    let placeholder: UIImage?
    @ViewBuilder let content: (UIImage) -> Content
    @State private var decoded: UIImage?

    var body: some View {
        Group {
            if let image = decoded ?? placeholder {
                content(image)
            } else {
                ProgressView().frame(maxWidth: .infinity, minHeight: 120)
            }
        }
        .task(id: url) {
            let url = url, maxSide = maxSide
            decoded = await Task.detached(priority: .userInitiated) {
                ImageFiles.decode(url, maxSide: maxSide).map { UIImage(cgImage: $0) }
            }.value
        }
    }
}

/// `UIScrollView` zooming hands sideways drags back to the pager once the picture is at rest.
private struct ZoomableImage: UIViewRepresentable {
    let image: UIImage

    func makeUIView(context: Context) -> ZoomView { ZoomView() }
    func updateUIView(_ view: ZoomView, context: Context) { view.show(image) }

    final class ZoomView: UIScrollView, UIScrollViewDelegate {
        private let imageView = UIImageView()

        init() {
            super.init(frame: .zero)
            delegate = self
            maximumZoomScale = 6
            showsHorizontalScrollIndicator = false
            showsVerticalScrollIndicator = false
            contentInsetAdjustmentBehavior = .never
            imageView.contentMode = .scaleAspectFit
            addSubview(imageView)
            let doubleTap = UITapGestureRecognizer(target: self, action: #selector(toggleZoom))
            doubleTap.numberOfTapsRequired = 2
            addGestureRecognizer(doubleTap)
        }

        @available(*, unavailable)
        required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

        func show(_ image: UIImage) {
            if imageView.image !== image { imageView.image = image }
        }

        override func layoutSubviews() {
            super.layoutSubviews()
            guard zoomScale == 1, imageView.frame.size != bounds.size else { return }
            imageView.frame = CGRect(origin: .zero, size: bounds.size)
            contentSize = bounds.size
        }

        func viewForZooming(in scrollView: UIScrollView) -> UIView? { imageView }

        @objc private func toggleZoom(_ tap: UITapGestureRecognizer) {
            guard zoomScale == 1 else { return setZoomScale(1, animated: true) }
            let point = tap.location(in: imageView)
            let size = CGSize(width: bounds.width / 2.5, height: bounds.height / 2.5)
            zoom(
                to: CGRect(x: point.x - size.width / 2, y: point.y - size.height / 2, width: size.width, height: size.height),
                animated: true
            )
        }
    }
}
