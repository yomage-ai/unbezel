import SwiftUI
import UIKit

extension TableCardUi {
    var isText: Bool { kind == "note" || kind == "link" }

    var kindIcon: String {
        switch kind {
        case "files": return "folder.fill"
        case "image": return "photo.fill"
        case "link": return "link"
        case "note": return "note.text"
        default: return "doc.fill"
        }
    }

    var primaryIcon: String {
        if kind == "note" { return "doc.on.doc" }
        if kind == "link" { return "safari" }
        if failed { return "arrow.clockwise" }
        return mine || !files.isEmpty ? "arrow.up.right.square" : "arrow.down.circle.fill"
    }
}

private let artHeight: CGFloat = 112

/// Tapping the card shows it. Tapping the bottom row runs the primary action.
struct TableCardTile: View {
    let card: TableCardUi
    let preview: UIImage?
    let selecting: Bool
    let selected: Bool
    let onTap: () -> Void
    let onPrimary: () -> Void

    var body: some View {
        let step = (stableHash(card.key) % 9 + 9) % 9 - 4
        VStack(spacing: 0) {
            Button(action: onTap) {
                tileContent(card)
                    .shadow(color: TablePaper.shadow.opacity(0.2), radius: 4, y: 3)
                    .rotationEffect(.degrees(selecting ? 0 : Double(step) * 0.65))
                    .frame(maxWidth: .infinity)
                    .frame(height: artHeight)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("\(card.name)，\(card.metaText)")
            .accessibilityHint(selecting ? "" : "查看")
            footer.frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
        }
        .padding(4)
        .background(selected ? unbezelCobalt.opacity(0.1) : .clear, in: RoundedRectangle(cornerRadius: 12))
        .overlay(alignment: .topLeading) {
            if card.count > 1 {
                Text("\(card.count) 项").font(.caption2).foregroundStyle(.white)
                    .padding(.horizontal, 7).padding(.vertical, 3)
                    .background(.black.opacity(0.65), in: Capsule())
            }
        }
        .overlay(alignment: .topTrailing) { newMark }
    }

    private func artwork(_ row: TableCardUi) -> String? {
        guard row.count <= 1, !row.isText else { return nil }
        switch (row.name as NSString).pathExtension.lowercased() {
        case "pdf", "doc", "docx", "md", "txt", "rtf", "pages", "ppt", "pptx", "xls", "xlsx", "csv": return "table_book"
        case "mp3", "wav", "flac", "m4a", "aac", "ogg": return "table_cassette"
        case "mp4", "mov", "mkv", "webm", "avi", "m4v": return "table_film"
        default: return nil
        }
    }

    @ViewBuilder private func tileContent(_ row: TableCardUi) -> some View {
        let link = row.kind == "link" ? URL(string: row.link) : nil
        let paper = Color(red: 1, green: 0.988, blue: 0.96)
        let name = (row.name as NSString).deletingPathExtension
        if let image = preview {
            VStack(spacing: 2) {
                Image(uiImage: image).resizable().scaledToFit().frame(maxHeight: 83)
                Text(name).font(.custom("Noteworthy-Bold", size: 11)).foregroundStyle(.black).lineLimit(1)
            }
            .padding(5).background(paper)
            .overlay(alignment: .top) {
                Rectangle().fill(Color(red: 0.87, green: 0.81, blue: 0.65).opacity(0.8))
                    .frame(width: 46, height: 11).rotationEffect(.degrees(-3)).offset(y: -4)
            }
        } else if row.kind == "note" {
            Image("table_note").resizable().scaledToFit()
                .overlay(alignment: .topLeading) {
                    Text(row.text).font(.system(size: 13, design: .serif)).foregroundStyle(.black)
                        .lineLimit(4).multilineTextAlignment(.leading).padding(.horizontal, 10).padding(.top, 27).padding(.bottom, 20)
                }
                .overlay(alignment: .bottomTrailing) {
                    Text(row.mine ? "我" : row.owner).font(.caption2).foregroundStyle(.black.opacity(0.65))
                        .lineLimit(1).padding(.horizontal, 9).padding(.bottom, 5)
                }
        } else if let art = artwork(row) {
            Image(art).resizable().scaledToFit()
                .overlay(alignment: art == "table_film" ? .bottom : .top) {
                    if art == "table_book" {
                        Text(name).font(.caption.bold()).foregroundStyle(.white).lineLimit(2)
                            .padding(.horizontal, 9).padding(.top, 18)
                    } else if art == "table_film" {
                        Text(row.name).font(.caption2.bold()).foregroundStyle(.white).lineLimit(1)
                            .padding(.horizontal, 6).padding(.bottom, 12)
                    } else {
                        Text(row.name).font(.caption2.bold()).foregroundStyle(.black).lineLimit(1)
                            .padding(.horizontal, 25).padding(.top, 9)
                    }
                }
        } else {
            VStack(spacing: 5) {
                Image(systemName: row.kindIcon)
                    .font(.title2).foregroundStyle(unbezelCobalt)
                Text(link?.host ?? row.name).font(.caption.weight(.semibold)).foregroundStyle(.black)
                    .lineLimit(link?.host == nil ? 2 : 1).truncationMode(.middle)
                if let path = link?.path, path.count > 1 {
                    Text(path).font(.caption2).foregroundStyle(.black.opacity(0.65)).lineLimit(1)
                }
            }.padding(10).frame(maxWidth: 150).background(paper)
        }
    }

    @ViewBuilder
    private var newMark: some View {
        if card.fresh {
            Text("新")
                .font(.caption2.weight(.semibold))
                .foregroundStyle(.white)
                .padding(.horizontal, 8)
                .padding(.vertical, 2)
                .background(unbezelCobalt, in: Capsule())
                .offset(x: 5, y: -8)
                .allowsHitTesting(false)
        }
    }

    // MARK: Bottom row

    @ViewBuilder
    private var footer: some View {
        if selecting {
            Button(action: onTap) {
                Label(
                    card.selectable ? (selected ? "已选择" : "选择") : (card.isText ? "便签不能多选" : card.statusLabel),
                    systemImage: selected ? "checkmark.circle.fill" : "circle"
                )
                .modifier(FooterLabel())
            }
            .buttonStyle(.plain)
            .foregroundStyle(selected ? unbezelCobalt : TablePaper.muted)
            .disabled(!card.selectable)
        } else if let fraction = card.fraction {
            VStack(alignment: .leading, spacing: 3) {
                ProgressView(value: min(max(fraction, 0), 1)).tint(unbezelCobalt)
                Text(card.progressText ?? "")
                    .font(.caption2)
                    .monospacedDigit()
                    .foregroundStyle(TablePaper.muted)
                    .lineLimit(1)
            }
            .padding(.horizontal, 12)
        } else if card.offline {
            Text(card.statusLabel).modifier(FooterLabel()).foregroundStyle(TablePaper.muted)
        } else {
            Button(action: onPrimary) {
                Label(card.primaryActionLabel, systemImage: card.primaryIcon).modifier(FooterLabel())
            }
            .buttonStyle(.plain)
            .foregroundStyle(unbezelCobalt)
        }
    }

    private struct FooterLabel: ViewModifier {
        func body(content: Content) -> some View {
            content
                .font(.footnote.weight(.semibold))
                .lineLimit(1)
                .padding(.horizontal, 12)
                .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
                .contentShape(Rectangle())
        }
    }
}

struct TableUploadTile: View {
    let upload: TableUploadUi

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            ProgressView().frame(maxWidth: .infinity).frame(height: artHeight)
            Text(upload.name)
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(Color(hex: 0x24221C))
                .lineLimit(1)
                .truncationMode(.middle)
                .padding(.top, 6)
            Text(upload.count > 1 ? "\(upload.statusText) · \(upload.count) 个文件" : upload.statusText)
                .font(.caption)
                .foregroundStyle(TablePaper.muted)
                .lineLimit(1)
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .combine)
    }
}

/// The shared arrangement. Hold a card to pick it up, release it in place for its menu.
struct TableSpaceView<Card: View>: View {
    let cards: [TableCardUi]
    let canDrag: Bool
    let onMenu: (TableCardUi) -> Void
    let onMove: (TableCardUi, CGPoint) -> Void
    let tile: (TableCardUi) -> Card

    @State private var zoom: CGFloat?
    @GestureState private var pinch: CGFloat = 1
    @State private var dragged: (key: String, offset: CGSize)?

    init(
        cards: [TableCardUi],
        canDrag: Bool,
        onMenu: @escaping (TableCardUi) -> Void,
        onMove: @escaping (TableCardUi, CGPoint) -> Void,
        @ViewBuilder tile: @escaping (TableCardUi) -> Card
    ) {
        self.cards = cards
        self.canDrag = canDrag
        self.onMenu = onMenu
        self.onMove = onMove
        self.tile = tile
    }

    private static var canvasWidth: CGFloat { 650 }
    private static var cardSize: CGSize { CGSize(width: 166, height: 214) }
    private static var cardScale: CGFloat { 0.83 }

    private static func clamp(_ value: CGFloat) -> CGFloat { min(2.5, max(0.45, value)) }

    var body: some View {
        GeometryReader { proxy in
            let fit = Self.clamp(proxy.size.width / Self.canvasWidth)
            let scale = Self.clamp((zoom ?? fit) * pinch)
            let ordered = cards.sorted { $0.layer < $1.layer }
            let bottom = ordered.map { CGFloat($0.spatialY) }.max() ?? 0
            let height = max(bottom + Self.cardSize.height * Self.cardScale + 80, proxy.size.height / scale)
            ScrollView([.horizontal, .vertical]) {
                ZStack(alignment: .topLeading) {
                    ForEach(ordered) { card in
                        let lifted = dragged?.key == card.key
                        let offset = lifted ? dragged?.offset ?? .zero : .zero
                        tile(card)
                            .dynamicTypeSize(...DynamicTypeSize.large)
                            .frame(width: Self.cardSize.width, height: Self.cardSize.height, alignment: .top)
                            .shadow(radius: lifted ? 10 : 0)
                            .scaleEffect(Self.cardScale, anchor: .topLeading)
                            .offset(
                                x: CGFloat(card.spatialX) + offset.width,
                                y: CGFloat(card.spatialY) + offset.height
                            )
                            .zIndex(lifted ? 1 : 0)
                    }
                }
                .frame(width: Self.canvasWidth, height: height, alignment: .topLeading)
                .scaleEffect(scale, anchor: .topLeading)
                .frame(width: Self.canvasWidth * scale, height: height * scale, alignment: .topLeading)
                .background(
                    HoldToDrag(isEnabled: canDrag) { phase in handle(phase, in: ordered, scale: scale) }
                )
            }
            .simultaneousGesture(
                MagnificationGesture()
                    .updating($pinch) { value, state, _ in state = value }
                    .onEnded { zoom = Self.clamp((zoom ?? fit) * $0) }
            )
            .overlay(alignment: .bottomTrailing) {
                Button { zoom = nil } label: {
                    Image(systemName: "arrow.up.left.and.arrow.down.right")
                        .foregroundStyle(TablePaper.ink)
                        .frame(width: 44, height: 44)
                        .contentShape(Circle())
                        .paperCapsule()
                }
                .buttonStyle(.plain)
                .accessibilityLabel("适应屏幕")
                .padding(14)
            }
        }
    }

    private func handle(_ phase: HoldToDrag.Phase, in ordered: [TableCardUi], scale: CGFloat) {
        switch phase {
        case .began(let point):
            let spot = CGPoint(x: point.x / scale, y: point.y / scale)
            let hit = ordered.last { card in
                CGRect(
                    x: CGFloat(card.spatialX),
                    y: CGFloat(card.spatialY),
                    width: Self.cardSize.width * Self.cardScale,
                    height: Self.cardSize.height * Self.cardScale
                ).contains(spot)
            }
            guard let hit else { return }
            UIImpactFeedbackGenerator(style: .medium).impactOccurred()
            dragged = (hit.key, .zero)
        case .moved(let distance):
            dragged?.offset = CGSize(width: distance.width / scale, height: distance.height / scale)
        case .ended:
            guard let (key, offset) = dragged else { return }
            dragged = nil
            guard let card = ordered.first(where: { $0.key == key }) else { return }
            if hypot(offset.width, offset.height) * scale < 10 {
                onMenu(card)
            } else {
                onMove(card, CGPoint(
                    x: CGFloat(card.spatialX) + offset.width,
                    y: CGFloat(card.spatialY) + offset.height
                ))
            }
        case .cancelled:
            dragged = nil
        }
    }
}

/// Adds a long-press recognizer to the enclosing scroll view.
///
/// UIKit then arbitrates between holding, scrolling, and tapping. A SwiftUI drag on each card
/// would stop the canvas from scrolling whenever a finger starts on a card.
private struct HoldToDrag: UIViewRepresentable {
    enum Phase {
        case began(CGPoint)
        case moved(CGSize)
        case ended
        case cancelled
    }

    let isEnabled: Bool
    let onPhase: (Phase) -> Void

    func makeUIView(context: Context) -> Probe { Probe() }

    func updateUIView(_ view: Probe, context: Context) {
        view.onPhase = onPhase
        view.recognizer.isEnabled = isEnabled
    }

    static func dismantleUIView(_ view: Probe, coordinator: ()) { view.detach() }

    final class Probe: UIView {
        var onPhase: ((Phase) -> Void)?
        private(set) lazy var recognizer: UILongPressGestureRecognizer = {
            let recognizer = UILongPressGestureRecognizer(target: self, action: #selector(changed))
            recognizer.minimumPressDuration = 0.35
            return recognizer
        }()
        private var start = CGPoint.zero

        override func didMoveToWindow() {
            super.didMoveToWindow()
            detach()
            guard window != nil else { return }
            var ancestor = superview
            while let view = ancestor, !(view is UIScrollView) { ancestor = view.superview }
            ancestor?.addGestureRecognizer(recognizer)
        }

        func detach() { recognizer.view?.removeGestureRecognizer(recognizer) }

        @objc private func changed() {
            let point = recognizer.location(in: self)
            switch recognizer.state {
            case .began:
                start = point
                onPhase?(.began(point))
            case .changed:
                onPhase?(.moved(CGSize(width: point.x - start.x, height: point.y - start.y)))
            case .ended:
                onPhase?(.ended)
            case .cancelled, .failed:
                onPhase?(.cancelled)
            default:
                break
            }
        }
    }
}
