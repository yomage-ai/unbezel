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

/// The same objects the desktop table draws for each kind of content.
private enum CardLook {
    case photo, note, book, cassette, paper

    private static let bookTypes: Set<String> = [
        "pdf", "doc", "docx", "md", "txt", "rtf", "pages", "ppt", "pptx", "xls", "xlsx", "csv",
    ]
    private static let audioTypes: Set<String> = ["mp3", "wav", "flac", "m4a", "aac", "ogg"]

    init(_ card: TableCardUi) {
        if card.isText {
            self = .note
        } else if card.kind == "image" {
            self = .photo
        } else if card.kind == "files" {
            self = .paper
        } else if Self.bookTypes.contains(card.fileExtension) {
            self = .book
        } else if Self.audioTypes.contains(card.fileExtension) {
            self = .cassette
        } else {
            self = .paper
        }
    }
}

private extension TableCardUi {
    var fileExtension: String { (name as NSString).pathExtension.lowercased() }
    var baseName: String { (name as NSString).deletingPathExtension }
}

private struct CardStyle {
    let surface: LinearGradient
    let edge: Color
    let radius: CGFloat
    let title: Color
    let meta: Color
    let action: Color

    var shape: RoundedRectangle { RoundedRectangle(cornerRadius: radius) }

    private static let cream = Color(hex: 0xFFF9E1)

    private static func gradient(_ stops: [(UInt32, CGFloat)]) -> LinearGradient {
        LinearGradient(
            stops: stops.map { Gradient.Stop(color: Color(hex: $0.0), location: $0.1) },
            startPoint: .top,
            endPoint: .bottom
        )
    }

    static let photo = CardStyle(
        surface: gradient([(0xFFFFFF, 0), (0xF7F6F1, 1)]),
        edge: Color(hex: 0xDFD9CE),
        radius: 4,
        title: Color(hex: 0x1B1A18),
        meta: TablePaper.muted,
        action: unbezelCobalt
    )
    static let note = CardStyle(
        surface: gradient([(0xF6DF7D, 0), (0xFFF19D, 0.18), (0xFFE67F, 1)]),
        edge: Color(hex: 0xE8D26E),
        radius: 3,
        title: TablePaper.ink,
        meta: Color(hex: 0x6F592B),
        action: Color(hex: 0x2F4CA9)
    )
    static let book = CardStyle(
        surface: gradient([(0x1B4FD4, 0), (0x1646EA, 0.58), (0x173FCA, 1)]),
        edge: Color(hex: 0x1335A8),
        radius: 6,
        title: cream,
        meta: cream.opacity(0.85),
        action: Color(hex: 0xFFDC71)
    )
    static let cassette = CardStyle(
        surface: gradient([(0x3B3937, 0), (0x272625, 0.55), (0x1D1C1B, 1)]),
        edge: Color(hex: 0x1D1C1B),
        radius: 11,
        title: Color(hex: 0xECE6D8),
        meta: Color(hex: 0xBDB6A6),
        action: Color(hex: 0xFDBA74)
    )
    static let paper = CardStyle(
        surface: gradient([(0xFDFDF9, 0), (0xF7F4EC, 1)]),
        edge: Color(hex: 0xDDD6C8),
        radius: 10,
        title: Color(hex: 0x24221C),
        meta: TablePaper.muted,
        action: unbezelCobalt
    )

    static func of(_ look: CardLook) -> CardStyle {
        switch look {
        case .photo: return photo
        case .note: return note
        case .book: return book
        case .cassette: return cassette
        case .paper: return paper
        }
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

    private var look: CardLook { CardLook(card) }
    private var style: CardStyle { CardStyle.of(look) }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Button(action: onTap) {
                face
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("\(card.name)，\(card.metaText)")
            .accessibilityHint(selecting ? "" : "查看")
            footer.frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
        }
        .background(alignment: .leading) {
            if look == .book { Color(hex: 0x09185C).opacity(0.4).frame(width: 12) }
        }
        .background(style.surface)
        .clipShape(style.shape)
        .overlay {
            style.shape.strokeBorder(selected ? unbezelCobalt : style.edge, lineWidth: selected ? 3 : 1)
        }
        .background {
            // Several files lie as a small stack.
            if card.kind == "files" {
                style.shape.fill(style.surface)
                    .overlay { style.shape.strokeBorder(style.edge) }
                    .rotationEffect(.degrees(2.5))
            }
        }
        .shadow(color: TablePaper.shadow.opacity(0.2), radius: 7, y: 5)
        .overlay(alignment: .top) { fastener }
        .overlay(alignment: .topTrailing) { newMark }
        // A card keeps its own slight angle wherever it lies.
        .rotationEffect(.degrees(Double(stableHash(card.key) % 4) * 0.4))
    }

    // MARK: Faces

    @ViewBuilder
    private var face: some View {
        switch look {
        case .photo:
            VStack(alignment: .leading, spacing: 2) { picture; caption }.padding([.horizontal, .top], 9)
        case .note:
            VStack(alignment: .leading, spacing: 0) {
                Text(card.text)
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(card.kind == "link" ? style.action : style.title)
                    .lineLimit(5)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: .infinity, minHeight: 98, alignment: .topLeading)
                PenStroke()
                meta
            }
            .padding(.horizontal, 14)
            .padding(.top, 28)
        case .book:
            VStack(alignment: .leading, spacing: 0) {
                VStack(alignment: .leading, spacing: 8) {
                    Text(card.fileExtension.uppercased()).font(.caption2.weight(.bold)).foregroundStyle(style.action)
                    Text(card.baseName)
                        .font(.headline)
                        .foregroundStyle(style.title)
                        .lineLimit(3)
                        .multilineTextAlignment(.leading)
                }
                .frame(maxWidth: .infinity, minHeight: artHeight + 13, alignment: .topLeading)
                meta
            }
            .padding(.leading, 24)
            .padding(.trailing, 12)
            .padding(.top, 16)
        case .cassette:
            VStack(alignment: .leading, spacing: 2) { Cassette(title: card.baseName); caption }
                .padding([.horizontal, .top], 9)
        case .paper:
            VStack(alignment: .leading, spacing: 2) {
                Image(systemName: card.kindIcon)
                    .font(.system(size: 40))
                    .foregroundStyle(style.action)
                    .frame(maxWidth: .infinity)
                    .frame(height: artHeight)
                    .overlay(alignment: .topLeading) {
                        Text(card.kind == "files" ? "\(card.count) 项" : card.fileExtension.prefix(4).uppercased())
                            .font(.caption2.weight(.bold))
                            .foregroundStyle(style.meta)
                    }
                caption
            }
            .padding(.horizontal, 12)
            .padding(.top, 9)
        }
    }

    private var picture: some View {
        // The overlay keeps a filled picture from widening the card.
        Rectangle()
            .fill(Color(hex: 0xECE8DD))
            .frame(height: artHeight)
            .overlay {
                if let preview {
                    Image(uiImage: preview).resizable().scaledToFill()
                } else {
                    Image(systemName: card.kindIcon).font(.largeTitle).foregroundStyle(TablePaper.muted)
                }
            }
            .clipShape(RoundedRectangle(cornerRadius: 2))
    }

    @ViewBuilder
    private var caption: some View {
        Text(card.name)
            .font(.subheadline.weight(.semibold))
            .foregroundStyle(style.title)
            .lineLimit(1)
            .truncationMode(.middle)
            .padding(.top, 6)
        meta
    }

    private var meta: some View {
        Text(card.metaText).font(.caption).foregroundStyle(style.meta).lineLimit(1)
    }

    @ViewBuilder
    private var fastener: some View {
        switch look {
        case .photo:
            LinearGradient(
                colors: [Color(hex: 0xD8CEB2), Color(hex: 0xECE4CE), Color(hex: 0xDDD4B8)],
                startPoint: .leading,
                endPoint: .trailing
            )
            .opacity(0.84)
            .frame(width: 56, height: 18)
            .rotationEffect(.degrees(-3))
            .offset(y: -8)
            .allowsHitTesting(false)
        case .note:
            Circle()
                .fill(RadialGradient(
                    stops: [
                        .init(color: Color(hex: 0xFFAC8F), location: 0),
                        .init(color: Color(hex: 0xEB431D), location: 0.45),
                        .init(color: Color(hex: 0xA81A06), location: 1),
                    ],
                    center: UnitPoint(x: 0.35, y: 0.3),
                    startRadius: 0,
                    endRadius: 11
                ))
                .frame(width: 14, height: 14)
                .shadow(color: Color(hex: 0x6B3B0A).opacity(0.35), radius: 1.5, x: 1, y: 3)
                .padding(.top, 8)
                .allowsHitTesting(false)
        default:
            EmptyView()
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

    private var footerInset: CGFloat { look == .book ? 24 : 12 }

    @ViewBuilder
    private var footer: some View {
        if selecting {
            Button(action: onTap) {
                Label(
                    card.selectable ? (selected ? "已选择" : "选择") : (card.isText ? "便签不能多选" : card.statusLabel),
                    systemImage: selected ? "checkmark.circle.fill" : "circle"
                )
                .modifier(FooterLabel(inset: footerInset))
            }
            .buttonStyle(.plain)
            .foregroundStyle(selected ? style.action : style.meta)
            .disabled(!card.selectable)
        } else if let fraction = card.fraction {
            VStack(alignment: .leading, spacing: 3) {
                ProgressView(value: min(max(fraction, 0), 1)).tint(style.action)
                Text(card.progressText ?? "")
                    .font(.caption2)
                    .monospacedDigit()
                    .foregroundStyle(style.meta)
                    .lineLimit(1)
            }
            .padding(.leading, footerInset)
            .padding(.trailing, 12)
        } else if card.offline {
            Text(card.statusLabel).modifier(FooterLabel(inset: footerInset)).foregroundStyle(style.meta)
        } else {
            Button(action: onPrimary) {
                Label(card.primaryActionLabel, systemImage: card.primaryIcon).modifier(FooterLabel(inset: footerInset))
            }
            .buttonStyle(.plain)
            .foregroundStyle(style.action)
        }
    }

    private struct FooterLabel: ViewModifier {
        let inset: CGFloat

        func body(content: Content) -> some View {
            content
                .font(.footnote.weight(.semibold))
                .lineLimit(1)
                .padding(.leading, inset)
                .padding(.trailing, 12)
                .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
                .contentShape(Rectangle())
        }
    }
}

/// The blue pen line the desktop draws under every note.
private struct PenStroke: View {
    var body: some View {
        Canvas { context, size in
            var line = Path()
            line.move(to: CGPoint(x: 2, y: size.height * 0.6))
            line.addCurve(
                to: CGPoint(x: size.width - 2, y: size.height * 0.5),
                control1: CGPoint(x: size.width * 0.35, y: 0),
                control2: CGPoint(x: size.width * 0.6, y: 0)
            )
            context.stroke(
                line,
                with: .color(Color(hex: 0x2F4CA9)),
                style: StrokeStyle(lineWidth: 2, lineCap: .round)
            )
        }
        .frame(width: 76, height: 6)
        .padding(.vertical, 5)
        .accessibilityHidden(true)
    }
}

private struct Cassette: View {
    let title: String

    var body: some View {
        VStack(spacing: 9) {
            HStack(alignment: .top, spacing: 6) {
                Text("A")
                    .font(.caption2.weight(.bold))
                    .foregroundStyle(Color(hex: 0xFEF1D7))
                    .padding(.horizontal, 5)
                    .background(Color(hex: 0x27251F), in: RoundedRectangle(cornerRadius: 3))
                Text(title).font(.caption.weight(.semibold)).foregroundStyle(Color(hex: 0x1D1C1A)).lineLimit(1)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 7)
            .padding(.vertical, 6)
            .frame(height: 58, alignment: .top)
            .background(LinearGradient(
                stops: [
                    .init(color: Color(hex: 0xFFF8DC), location: 0),
                    .init(color: Color(hex: 0xFFF8DC), location: 0.50),
                    .init(color: Color(hex: 0xFE8739), location: 0.51),
                    .init(color: Color(hex: 0xF23213), location: 0.86),
                    .init(color: Color(hex: 0xEDDBB8), location: 0.87),
                    .init(color: Color(hex: 0xEDDBB8), location: 1),
                ],
                startPoint: .top,
                endPoint: .bottom
            ))
            .clipShape(RoundedRectangle(cornerRadius: 6))
            HStack {
                reel
                Spacer()
                reel
            }
            .padding(.horizontal, 12)
            .frame(height: 36)
            .background(Color(hex: 0x121211), in: Capsule())
            .padding(.horizontal, 14)
        }
        .frame(height: artHeight, alignment: .top)
    }

    private var reel: some View {
        Circle()
            .strokeBorder(Color(hex: 0xEBDEC3), style: StrokeStyle(lineWidth: 4, dash: [4, 3]))
            .overlay { Circle().fill(Color(hex: 0xEBDEC3)).frame(width: 6, height: 6) }
            .frame(width: 22, height: 22)
    }
}

struct TableUploadTile: View {
    let upload: TableUploadUi

    var body: some View {
        let style = CardStyle.paper
        VStack(alignment: .leading, spacing: 2) {
            ProgressView().frame(maxWidth: .infinity).frame(height: artHeight)
            Text(upload.name)
                .font(.subheadline.weight(.semibold))
                .foregroundStyle(style.title)
                .lineLimit(1)
                .truncationMode(.middle)
                .padding(.top, 6)
            Text(upload.count > 1 ? "\(upload.statusText) · \(upload.count) 个文件" : upload.statusText)
                .font(.caption)
                .foregroundStyle(style.meta)
                .lineLimit(1)
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(style.surface)
        .clipShape(style.shape)
        .overlay { style.shape.strokeBorder(style.edge) }
        .shadow(color: TablePaper.shadow.opacity(0.2), radius: 7, y: 5)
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
