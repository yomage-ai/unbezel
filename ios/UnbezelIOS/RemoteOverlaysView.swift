import PhotosUI
import SwiftUI
import UIKit

// MARK: - UU-Style Draggable Edge-Snapping Floating Ball

struct FloatingControlBallView: View {
    let containerSize: CGSize
    let safeAreaInsets: EdgeInsets
    let hudVisible: Bool
    let isPointerMode: Bool
    let isViewOnly: Bool
    let dragLocked: Bool
    let privacyCurtainActive: Bool
    let onTap: () -> Void

    @State private var snappedToRight = true
    @State private var normalizedY: CGFloat = 0.42
    @State private var dragTranslation: CGSize = .zero
    @State private var isDragging = false

    private let ballDiameter: CGFloat = 48
    private let edgeMargin: CGFloat = 10

    private var baseCenter: CGPoint {
        let minX = safeAreaInsets.leading + edgeMargin + ballDiameter / 2
        let maxX = max(minX, containerSize.width - safeAreaInsets.trailing - edgeMargin - ballDiameter / 2)
        let minY = safeAreaInsets.top + 68 + ballDiameter / 2
        let maxY = max(minY, containerSize.height - safeAreaInsets.bottom - 72 - ballDiameter / 2)
        let x = snappedToRight ? maxX : minX
        let y = minY + (maxY - minY) * min(max(normalizedY, 0), 1)
        return CGPoint(x: x, y: y)
    }

    private var livePosition: CGPoint {
        let rawX = baseCenter.x + dragTranslation.width
        let rawY = baseCenter.y + dragTranslation.height
        let minX = safeAreaInsets.leading + edgeMargin + ballDiameter / 2
        let maxX = max(minX, containerSize.width - safeAreaInsets.trailing - edgeMargin - ballDiameter / 2)
        let minY = safeAreaInsets.top + 52 + ballDiameter / 2
        let maxY = max(minY, containerSize.height - safeAreaInsets.bottom - 52 - ballDiameter / 2)
        return CGPoint(
            x: min(max(rawX, minX), maxX),
            y: min(max(rawY, minY), maxY)
        )
    }

    private var ringColor: Color {
        if privacyCurtainActive { return StagePalette.ok }
        if dragLocked { return unbezelCobalt }
        if isViewOnly { return StagePalette.warn }
        return hudVisible ? unbezelCobalt : Color.white.opacity(0.32)
    }

    var body: some View {
        ZStack {
            Circle()
                .fill(Color(hex: 0x151B28).opacity(hudVisible || isDragging ? 0.92 : 0.72))
                .frame(width: ballDiameter, height: ballDiameter)
                .overlay {
                    Circle().strokeBorder(ringColor, lineWidth: hudVisible || privacyCurtainActive || dragLocked ? 2 : 1.2)
                }
                .shadow(color: Color.black.opacity(0.45), radius: 8, y: 3)

            Image(systemName: hudVisible ? "xmark" : (isPointerMode ? "cursorarrow.motionlines" : "hand.tap"))
                .font(.system(size: 18, weight: .semibold))
                .foregroundStyle(.white)
        }
        .overlay(alignment: .topTrailing) {
            if privacyCurtainActive {
                Image(systemName: "lock.shield.fill")
                    .font(.system(size: 11, weight: .bold))
                    .foregroundStyle(.white)
                    .padding(4)
                    .background(unbezelCobalt, in: Circle())
                    .overlay { Circle().strokeBorder(Color(hex: 0x0F131C), lineWidth: 1.5) }
                    .offset(x: 4, y: -4)
            } else if dragLocked {
                Image(systemName: "lock.fill")
                    .font(.system(size: 9, weight: .bold))
                    .foregroundStyle(.white)
                    .padding(4)
                    .background(unbezelCobalt, in: Circle())
                    .offset(x: 3, y: -3)
            } else if isViewOnly {
                Circle()
                    .fill(StagePalette.warn)
                    .frame(width: 10, height: 10)
                    .overlay { Circle().strokeBorder(Color(hex: 0x0F131C), lineWidth: 1.5) }
                    .offset(x: 2, y: -2)
            }
        }
        .position(livePosition)
        .gesture(
            DragGesture(minimumDistance: 0)
                .onChanged { value in
                    if hypot(value.translation.width, value.translation.height) > 5 {
                        isDragging = true
                    }
                    dragTranslation = value.translation
                }
                .onEnded { value in
                    let moved = hypot(value.translation.width, value.translation.height)
                    if moved <= 6 {
                        dragTranslation = .zero
                        isDragging = false
                        onTap()
                        return
                    }
                    let finalPt = livePosition
                    let minY = safeAreaInsets.top + 68 + ballDiameter / 2
                    let maxY = max(minY + 1, containerSize.height - safeAreaInsets.bottom - 72 - ballDiameter / 2)
                    let nextY = min(max((finalPt.y - minY) / (maxY - minY), 0), 1)
                    let snapRight = finalPt.x >= containerSize.width * 0.5
                    withAnimation(.spring(response: 0.28, dampingFraction: 0.82)) {
                        snappedToRight = snapRight
                        normalizedY = nextY
                        dragTranslation = .zero
                        isDragging = false
                    }
                }
        )
        .accessibilityLabel(hudVisible ? "收起远控悬浮控制条" : "展开远控悬浮控制条")
        .accessibilityValue(privacyCurtainActive ? "隐私黑屏已开启" : (isViewOnly ? "仅查看" : "可控制"))
    }
}

// MARK: - 2D Mini Multi-Display Spatial Map

struct MultiDisplayMiniMapView: View {
    let displays: [RemoteDisplayUi]
    let monitorCount: Int
    let activeDisplayIndex: UInt32
    let onSelectDisplay: (UInt32) -> Void

    private var effectiveDisplays: [RemoteDisplayUi] {
        if !displays.isEmpty { return displays }
        let count: Int = max(monitorCount, 1)
        var result: [RemoteDisplayUi] = []
        result.reserveCapacity(count)
        for idx in 0..<count {
            let syntheticIndex = UInt32(idx)
            let displayNumber = idx + 1
            let xPos = Int32(idx * 1920)
            let primary = idx == 0
            result.append(
                RemoteDisplayUi(
                    syntheticIndex: syntheticIndex,
                    name: "显示器 \(displayNumber)",
                    width: 1920,
                    height: 1080,
                    x: xPos,
                    y: 0,
                    isPrimary: primary,
                    scaleFactor: 1.0
                )
            )
        }
        return result
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            GeometryReader { geo in
                let list = effectiveDisplays
                let minX = list.map { CGFloat($0.x) }.min() ?? 0
                let minY = list.map { CGFloat($0.y) }.min() ?? 0
                let maxX = list.map { CGFloat($0.x) + CGFloat(max($0.width, 640)) }.max() ?? 1920
                let maxY = list.map { CGFloat($0.y) + CGFloat(max($0.height, 360)) }.max() ?? 1080
                let totalW = max(maxX - minX, 1)
                let totalH = max(maxY - minY, 1)
                let pad: CGFloat = 12
                let availW = max(geo.size.width - pad * 2, 1)
                let availH = max(geo.size.height - pad * 2, 1)
                let scale = min(availW / totalW, availH / totalH)
                let drawnW = totalW * scale
                let drawnH = totalH * scale
                let originX = (geo.size.width - drawnW) * 0.5
                let originY = (geo.size.height - drawnH) * 0.5

                ZStack(alignment: .topLeading) {
                    RoundedRectangle(cornerRadius: 12)
                        .fill(UnbezelPalette.muted)
                        .overlay { RoundedRectangle(cornerRadius: 12).strokeBorder(UnbezelPalette.border) }

                    ForEach(list) { disp in
                        let w = max(CGFloat(max(disp.width, 640)) * scale - 4, 34)
                        let h = max(CGFloat(max(disp.height, 360)) * scale - 4, 26)
                        let rx = originX + (CGFloat(disp.x) - minX) * scale + 2
                        let ry = originY + (CGFloat(disp.y) - minY) * scale + 2
                        let selected = disp.index == activeDisplayIndex

                        Button {
                            onSelectDisplay(disp.index)
                        } label: {
                            VStack(spacing: 1) {
                                HStack(spacing: 2) {
                                    Text("\(disp.index + 1)")
                                        .font(.caption.weight(.bold))
                                    if disp.isPrimary {
                                        Image(systemName: "star.fill")
                                            .font(.system(size: 8))
                                    }
                                }
                                if disp.width > 0 && disp.height > 0 {
                                    Text("\(disp.width)×\(disp.height)")
                                        .font(.system(size: 8, design: .monospaced))
                                        .lineLimit(1)
                                        .minimumScaleFactor(0.7)
                                }
                            }
                            .foregroundStyle(selected ? .white : UnbezelPalette.ink)
                            .frame(width: w, height: h)
                            .background(
                                selected ? unbezelCobalt : UnbezelPalette.surface,
                                in: RoundedRectangle(cornerRadius: 7)
                            )
                            .overlay {
                                RoundedRectangle(cornerRadius: 7)
                                    .strokeBorder(selected ? unbezelCobalt : UnbezelPalette.borderStrong, lineWidth: selected ? 2 : 1)
                            }
                            .shadow(color: Color.black.opacity(selected ? 0.16 : 0.06), radius: 3, y: 1)
                        }
                        .buttonStyle(.plain)
                        .offset(x: rx, y: ry)
                    }
                }
            }
            .frame(height: 112)

            VStack(spacing: 4) {
                ForEach(effectiveDisplays) { disp in
                    let selected = disp.index == activeDisplayIndex
                    Button {
                        onSelectDisplay(disp.index)
                    } label: {
                        HStack(spacing: 8) {
                            Image(systemName: selected ? "checkmark.circle.fill" : "display")
                                .foregroundStyle(selected ? unbezelCobalt : UnbezelPalette.secondary)
                            VStack(alignment: .leading, spacing: 1) {
                                HStack(spacing: 5) {
                                    Text(disp.name.isEmpty ? "显示器 \(disp.index + 1)" : disp.name)
                                        .font(.subheadline.weight(.semibold))
                                        .foregroundStyle(UnbezelPalette.ink)
                                        .lineLimit(1)
                                    if disp.isPrimary {
                                        Text("主屏")
                                            .font(.caption2.weight(.semibold))
                                            .foregroundStyle(unbezelCobalt)
                                            .padding(.horizontal, 6)
                                            .padding(.vertical, 1)
                                            .background(UnbezelPalette.wash, in: Capsule())
                                    }
                                }
                                if disp.width > 0 && disp.height > 0 {
                                    let scaleStr = disp.scaleFactor > 1.05
                                        ? String(format: " · %.0f%%", disp.scaleFactor * 100)
                                        : ""
                                    Text("\(disp.width) × \(disp.height)\(scaleStr)")
                                        .font(.caption2.monospaced())
                                        .foregroundStyle(UnbezelPalette.secondary)
                                }
                            }
                            Spacer()
                        }
                        .padding(.horizontal, 10)
                        .frame(minHeight: 42)
                        .background(selected ? UnbezelPalette.wash : UnbezelPalette.surface, in: RoundedRectangle(cornerRadius: 10))
                        .overlay {
                            RoundedRectangle(cornerRadius: 10)
                                .strokeBorder(selected ? unbezelCobalt.opacity(0.45) : UnbezelPalette.border)
                        }
                    }
                    .buttonStyle(.plain)
                }
            }
        }
    }
}

private extension RemoteDisplayUi {
    init(
        syntheticIndex: UInt32,
        name: String,
        width: UInt32,
        height: UInt32,
        x: Int32,
        y: Int32,
        isPrimary: Bool,
        scaleFactor: Float
    ) {
        let json: [String: Any] = [
            "index": syntheticIndex,
            "name": name,
            "width": width,
            "height": height,
            "x": x,
            "y": y,
            "is_primary": isPrimary,
            "scale_factor": scaleFactor,
        ]
        if let data = try? JSONSerialization.data(withJSONObject: json),
           let decoded = try? JSONDecoder().decode(RemoteDisplayUi.self, from: data) {
            self = decoded
        } else {
            fatalError("synthetic RemoteDisplayUi decode failed")
        }
    }
}

// MARK: - In-Stream Personal Space Collaboration Capsule

struct PersonalSpaceCollabCapsule: View {
    let targetLabel: String
    let canInteract: Bool
    let canPullClipboard: Bool
    let tableUnread: Int
    let onPickPhotos: () -> Void
    let onPickFiles: () -> Void
    let onPushClipboardAndPaste: () -> Void
    let onPullClipboard: () -> Void
    let onOpenCoffeeTable: () -> Void
    let onClose: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Image(systemName: "sparkles.rectangle.stack")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(unbezelCobalt)
                Text("个人空间协同 · \(targetLabel)")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.white)
                    .lineLimit(1)
                Spacer()
                Button(action: onClose) {
                    Image(systemName: "xmark.circle.fill")
                        .font(.body)
                        .foregroundStyle(StagePalette.muted)
                        .frame(width: 32, height: 32)
                }
                .buttonStyle(.plain)
            }

            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 8) {
                    collabPill("投递照片", icon: "photo.on.rectangle.angled", primary: true, action: onPickPhotos)
                    collabPill("投递文件", icon: "doc.badge.arrow.up", primary: false, action: onPickFiles)
                    collabPill("推剪贴板并粘贴", icon: "doc.on.clipboard.fill", primary: false, enabled: canInteract, action: onPushClipboardAndPaste)
                    collabPill("拉取桌面剪贴板", icon: "arrow.down.doc", primary: false, enabled: canPullClipboard, action: onPullClipboard)
                    collabPill(
                        tableUnread > 0 ? "共享茶几 (\(tableUnread))" : "共享茶几",
                        icon: "square.stack.3d.up",
                        primary: false,
                        action: onOpenCoffeeTable
                    )
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
        .background(Color(hex: 0x151B28).opacity(0.94), in: RoundedRectangle(cornerRadius: 16))
        .overlay { RoundedRectangle(cornerRadius: 16).strokeBorder(StagePalette.border) }
        .shadow(color: Color.black.opacity(0.45), radius: 12, y: 4)
    }

    private func collabPill(
        _ title: String,
        icon: String,
        primary: Bool,
        enabled: Bool = true,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            HStack(spacing: 6) {
                Image(systemName: icon)
                    .font(.caption.weight(.semibold))
                Text(title)
                    .font(.caption.weight(.semibold))
                    .lineLimit(1)
            }
            .foregroundStyle(.white)
            .padding(.horizontal, 12)
            .frame(minHeight: 40)
            .background(primary ? unbezelCobalt : StagePalette.control, in: Capsule())
            .overlay {
                if !primary { Capsule().strokeBorder(StagePalette.border) }
            }
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .disabled(!enabled)
        .opacity(enabled ? 1 : 0.45)
    }
}

// MARK: - Safe Adaptive Display Computation (Phone 16:9 Clamped vs iPad Native)

enum SafeAdaptiveDisplaySizer {
    /// Computes safe logical width/height/scale for `SetAdaptiveDisplay`:
    /// - iPhone (both portrait & landscape): ALWAYS negotiates a landscape 16:9 HiDPI size
    ///   (`1600×900` or `1280×720`) so a narrow portrait phone NEVER squashes the desktop!
    /// - iPad: preserves the tablet's natural viewport proportion with a desktop-friendly floor.
    static func computeTarget(
        viewportSize: CGSize,
        displayScale: CGFloat
    ) -> (width: UInt32, height: UInt32, scaleFactor: Float, summary: String) {
        let isPad = UIDevice.current.userInterfaceIdiom == .pad
        let safeScale = Float(min(max(displayScale, UIScreen.main.scale, 1.0), 3.0))

        if !isPad {
            let screenLongPt = max(UIScreen.main.bounds.width, UIScreen.main.bounds.height)
            // Always 16:9 landscape HiDPI on iPhone regardless of current phone orientation
            if screenLongPt >= 840 {
                return (1600, 900, 2.0, "1600×900 (16:9 手机安全比例 @2x)")
            } else {
                return (1280, 720, 2.0, "1280×720 (16:9 手机安全比例 @2x)")
            }
        }

        // iPad: keep native tablet aspect ratio with sensible desktop minimum
        let base = (viewportSize.width > 100 && viewportSize.height > 100)
            ? viewportSize
            : UIScreen.main.bounds.size
        let rawW = max(base.width, 768)
        let rawH = max(base.height, 640)
        // Ensure even dimensions
        let evenW = UInt32(max(Int(round(rawW)) & ~1, 768))
        let evenH = UInt32(max(Int(round(rawH)) & ~1, 640))
        return (evenW, evenH, safeScale, "\(evenW)×\(evenH) pt @\(Int(round(safeScale)))x")
    }
}

// MARK: - Security & Quality Drawer Sheet

struct RemoteSecurityAndQualitySheet: View {
    @Environment(\.dismiss) private var dismiss

    let remote: RemoteUiSnapshot
    let viewportSize: CGSize
    let displayScale: CGFloat
    let autoUnmuteOnHeadphones: Bool
    let onTogglePrivacyMask: (Bool) -> Void
    let onToggleLockOnDisconnect: (Bool) -> Void
    let onToggleAdaptive: (Bool) -> Void
    let onSelectMode: (String) -> Void
    let onSelectDisplay: (UInt32) -> Void
    let onToggleAudioMuted: (Bool) -> Void
    let onToggleAutoUnmuteOnHeadphones: (Bool) -> Void
    let onRefreshPng: () -> Void
    let onWake: () -> Void
    let onReleaseAllInput: () -> Void

    private var stream: RemoteStreamUiSnapshot { remote.stream }

    var body: some View {
        let adaptiveSpec = SafeAdaptiveDisplaySizer.computeTarget(
            viewportSize: viewportSize,
            displayScale: displayScale
        )

        NavigationStack {
            List {
                Section {
                    Toggle(
                        isOn: Binding(
                            get: { remote.privacyMaskDisplay },
                            set: { onTogglePrivacyMask($0) }
                        )
                    ) {
                        VStack(alignment: .leading, spacing: 2) {
                            Label("远控时开启隐私黑屏", systemImage: "lock.shield")
                                .font(.subheadline.weight(.medium))
                            Text("隐藏被控电脑物理屏画面，被控端连按 Esc × 3 可随时解除。")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .disabled(!remote.privacyCurtainSupported || remote.viewTarget == nil)

                    Toggle(
                        isOn: Binding(
                            get: { remote.privacyLockOnDisconnect },
                            set: { onToggleLockOnDisconnect($0) }
                        )
                    ) {
                        VStack(alignment: .leading, spacing: 2) {
                            Label("断开远控后自动锁屏", systemImage: "lock.desktopcomputer")
                                .font(.subheadline.weight(.medium))
                            Text("断开本次远控后自动锁定被控电脑（同个人空间接力不误锁屏）。")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .disabled(!remote.privacyCurtainSupported || remote.viewTarget == nil)
                } header: {
                    Text("隐私与安全")
                } footer: {
                    if !remote.privacyCurtainSupported {
                        Text("当前被控端暂未开放或不支持会话级隐私黑屏与断开自动锁屏。")
                    } else if remote.privacyCurtainActive {
                        Text("隐私黑屏正在生效，悬浮球已点亮盾牌徽标。")
                    }
                }

                Section("画质模式") {
                    Picker(
                        "画质模式",
                        selection: Binding(
                            get: {
                                switch stream.mode {
                                case "", "lossless": return "hybrid"
                                default: return stream.mode
                                }
                            },
                            set: { onSelectMode($0) }
                        )
                    ) {
                        Text("智能混合（默认 · 文字清晰兼顾视频）").tag("hybrid")
                        Text("清晰桌面（纯无损优先）").tag("sharp")
                        Text("流畅视频（高帧率低码率）").tag("video")
                    }
                    .pickerStyle(.inline)
                    .labelsHidden()
                }

                Section {
                    Toggle(
                        "适配本屏尺寸",
                        isOn: Binding(
                            get: { stream.adaptiveResolution },
                            set: { onToggleAdaptive($0) }
                        )
                    )
                    .frame(minHeight: 44)
                    .disabled(remote.viewTarget == nil)
                } header: {
                    Text("显示适配")
                } footer: {
                    Text("开启后向被控端协商安全 HiDPI 显示模式（\(adaptiveSpec.summary)），绝不以狭长竖屏像素挤乱桌面；断开远控后自动无条件还原原分辨率。")
                }

                if remote.monitorCount > 1 || remote.displays.count > 1 {
                    Section("多显示器拓扑（三指左右轻扫可快切）") {
                        MultiDisplayMiniMapView(
                            displays: remote.displays,
                            monitorCount: remote.monitorCount,
                            activeDisplayIndex: stream.displayIndex,
                            onSelectDisplay: onSelectDisplay
                        )
                        .padding(.vertical, 4)
                    }
                }

                Section("远端声音") {
                    Toggle(
                        "开启远端声音",
                        isOn: Binding(
                            get: { stream.audioSupported && !stream.audioMuted },
                            set: { onToggleAudioMuted(!$0) }
                        )
                    )
                    .disabled(!stream.audioSupported)

                    Toggle(
                        "连接耳机时自动开启远端声音",
                        isOn: Binding(
                            get: { autoUnmuteOnHeadphones },
                            set: { onToggleAutoUnmuteOnHeadphones($0) }
                        )
                    )
                }

                Section("实时串流遥测") {
                    LabeledContent("状态", value: stream.active ? "USP 零拷贝硬解串流" : "单帧兼容模式")
                    if stream.active {
                        if !stream.transport.isEmpty {
                            LabeledContent("传输路径", value: stream.transport)
                        }
                        if !stream.codec.isEmpty {
                            LabeledContent("编码格式", value: stream.codec)
                        }
                        if stream.width > 0 && stream.height > 0 {
                            LabeledContent("分辨率", value: "\(stream.width) × \(stream.height)")
                        }
                        LabeledContent("帧率", value: String(format: "%.0f fps", stream.fps))
                        LabeledContent("往返延迟", value: String(format: "%.1f ms", stream.rttMs))
                        if stream.bitrateKbps > 0 {
                            LabeledContent("实时码率", value: "\(stream.bitrateKbps) kbps")
                        }
                    }
                }

                Section("应急操作") {
                    if remote.targetScreenOff {
                        Button {
                            onWake()
                        } label: {
                            Label("唤醒远端屏幕", systemImage: "sun.max.fill")
                        }
                    }

                    Button {
                        onRefreshPng()
                    } label: {
                        Label("手动刷新单帧画面（兜底）", systemImage: "arrow.clockwise")
                    }
                    .disabled(!remote.canPreview)

                    Button(role: .destructive) {
                        onReleaseAllInput()
                    } label: {
                        Label("释放全部按键与鼠标键", systemImage: "escape")
                    }
                }
            }
            .navigationTitle("安全与画质")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("完成") { dismiss() }
                }
            }
        }
        .preferredColorScheme(.light)
        .tint(unbezelCobalt)
    }
}

// MARK: - Soft Keyboard IME Bar (Empty Backspace/Enter Passthrough + Lease-Governed InputText)

struct RemoteSoftKeyboardBar: View {
    @Binding var text: String
    let canInteract: Bool
    let onCommitText: (String) -> Void
    let onEmptyBackspace: () -> Void
    let onEmptyEnter: () -> Void
    let onDismiss: () -> Void

    var body: some View {
        HStack(spacing: 8) {
            RemoteBackspaceAwareTextField(
                text: $text,
                placeholder: "输入文字发送（空框按退格/回车直传远端）",
                isSecurePerKeyMode: false,
                onSubmit: {
                    let current = text
                    if current.isEmpty {
                        onEmptyEnter()
                    } else {
                        text = ""
                        onCommitText(current)
                    }
                },
                onEmptyBackspace: onEmptyBackspace,
                onPerKeyCharacter: { _ in }
            )
            .frame(height: 40)
            .padding(.horizontal, 12)
            .background(StagePalette.control, in: RoundedRectangle(cornerRadius: 10))
            .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(StagePalette.border) }

            Button {
                let current = text
                if current.isEmpty {
                    onEmptyEnter()
                } else {
                    text = ""
                    onCommitText(current)
                }
            } label: {
                Text(text.isEmpty ? "回车" : "发送")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(.white)
                    .padding(.horizontal, 14)
                    .frame(height: 40)
                    .background(canInteract ? unbezelCobalt : StagePalette.control, in: RoundedRectangle(cornerRadius: 10))
            }
            .buttonStyle(.plain)
            .disabled(!canInteract)

            Button(action: onDismiss) {
                Image(systemName: "keyboard.chevron.compact.down")
                    .font(.body.weight(.semibold))
                    .foregroundStyle(.white)
                    .frame(width: 40, height: 40)
                    .background(StagePalette.control, in: RoundedRectangle(cornerRadius: 10))
                    .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(StagePalette.border) }
            }
            .buttonStyle(.plain)
            .accessibilityLabel("收起软键盘")
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 8)
        .background(Color(hex: 0x121722).opacity(0.96))
        .overlay(alignment: .top) {
            Rectangle().fill(StagePalette.border.opacity(0.8)).frame(height: 1)
        }
    }
}

// MARK: - Secure Lock Screen Unlock Bar (Per-Key HID + Windows SAS + InputFeedback Banner)

struct SecureLockScreenBar: View {
    let isTargetMac: Bool
    let canInteract: Bool
    let inputFeedback: String?
    let onSendKey: (String) -> Void
    let onSendChord: ([String], String) -> Void
    let onDismiss: () -> Void

    @State private var scratch = ""
    @State private var typedDotCount = 0

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Image(systemName: "lock.fill")
                    .font(.caption.weight(.bold))
                    .foregroundStyle(StagePalette.warn)
                Text("远端屏幕已锁定 · 安全逐键解锁")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.white)
                Spacer()
                if !isTargetMac {
                    Button {
                        onSendChord(["ControlLeft", "AltLeft"], "Delete")
                    } label: {
                        Label("Ctrl+Alt+Del", systemImage: "key.fill")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(.white)
                            .padding(.horizontal, 10)
                            .frame(height: 30)
                            .background(unbezelCobalt, in: Capsule())
                    }
                    .buttonStyle(.plain)
                    .disabled(!canInteract)
                }
                Button(action: onDismiss) {
                    Image(systemName: "xmark")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(StagePalette.muted)
                        .frame(width: 28, height: 28)
                }
                .buttonStyle(.plain)
                .accessibilityLabel("收起锁屏解锁条")
            }

            if let feedback = inputFeedback, !feedback.isEmpty {
                HStack(alignment: .top, spacing: 6) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.caption)
                        .foregroundStyle(StagePalette.warn)
                    Text(feedback)
                        .font(.caption2)
                        .foregroundStyle(StagePalette.warn)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(StagePalette.warn.opacity(0.14), in: RoundedRectangle(cornerRadius: 8))
            }

            HStack(spacing: 8) {
                RemoteBackspaceAwareTextField(
                    text: $scratch,
                    placeholder: typedDotCount > 0 ? String(repeating: "•", count: min(typedDotCount, 16)) : "逐键输入锁屏密码（禁用联想与保存）",
                    isSecurePerKeyMode: true,
                    onSubmit: {
                        typedDotCount = 0
                        onSendKey("Enter")
                    },
                    onEmptyBackspace: {
                        typedDotCount = max(0, typedDotCount - 1)
                        onSendKey("Backspace")
                    },
                    onPerKeyCharacter: { ch in
                        guard canInteract else { return }
                        if let mapped = AsciiKeyCodeMapper.map(character: ch) {
                            if mapped.shift {
                                onSendChord(["ShiftLeft"], mapped.code)
                            } else {
                                onSendKey(mapped.code)
                            }
                            typedDotCount += 1
                        }
                    }
                )
                .frame(height: 40)
                .padding(.horizontal, 12)
                .background(StagePalette.control, in: RoundedRectangle(cornerRadius: 10))
                .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(StagePalette.warn.opacity(0.5)) }

                Button {
                    typedDotCount = 0
                    onSendKey("Enter")
                } label: {
                    Text("解锁")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(.white)
                        .padding(.horizontal, 14)
                        .frame(height: 40)
                        .background(canInteract ? unbezelCobalt : StagePalette.control, in: RoundedRectangle(cornerRadius: 10))
                }
                .buttonStyle(.plain)
                .disabled(!canInteract)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
        .background(Color(hex: 0x131824).opacity(0.97))
        .overlay(alignment: .top) {
            Rectangle().fill(StagePalette.warn.opacity(0.45)).frame(height: 1)
        }
    }
}

/// Custom `UITextField` wrapper supporting empty-field `Backspace`/`Enter` passthrough
/// and zero-retention per-key HID dispatch for secure lock-screen unlocking.
private struct RemoteBackspaceAwareTextField: UIViewRepresentable {
    @Binding var text: String
    let placeholder: String
    let isSecurePerKeyMode: Bool
    let onSubmit: () -> Void
    let onEmptyBackspace: () -> Void
    let onPerKeyCharacter: (Character) -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator(parent: self)
    }

    func makeUIView(context: Context) -> BackspaceAwareUITextField {
        let tf = BackspaceAwareUITextField()
        tf.delegate = context.coordinator
        tf.textColor = .white
        tf.tintColor = UIColor(red: 0x28 / 255.0, green: 0x4E / 255.0, blue: 0xF5 / 255.0, alpha: 1.0)
        tf.font = .preferredFont(forTextStyle: .subheadline)
        tf.returnKeyType = isSecurePerKeyMode ? .go : .send
        tf.enablesReturnKeyAutomatically = false
        tf.keyboardAppearance = .dark
        tf.onEmptyDeleteBackward = { [weak coordinator = context.coordinator] in
            coordinator?.parent.onEmptyBackspace()
        }
        tf.addTarget(context.coordinator, action: #selector(Coordinator.textDidChange(_:)), for: .editingChanged)
        configure(tf)
        DispatchQueue.main.async {
            if tf.window != nil && !tf.isFirstResponder {
                tf.becomeFirstResponder()
            }
        }
        return tf
    }

    func updateUIView(_ uiView: BackspaceAwareUITextField, context: Context) {
        context.coordinator.parent = self
        configure(uiView)
        if !isSecurePerKeyMode && uiView.markedTextRange == nil && uiView.text != text {
            uiView.text = text
        } else if isSecurePerKeyMode && !(uiView.text ?? "").isEmpty {
            uiView.text = ""
        }
    }

    private func configure(_ tf: BackspaceAwareUITextField) {
        tf.attributedPlaceholder = NSAttributedString(
            string: placeholder,
            attributes: [.foregroundColor: UIColor(white: 0.72, alpha: 0.75)]
        )
        if isSecurePerKeyMode {
            tf.isSecureTextEntry = true
            tf.keyboardType = .asciiCapable
            tf.autocorrectionType = .no
            tf.autocapitalizationType = .none
            tf.spellCheckingType = .no
            tf.smartQuotesType = .no
            tf.smartDashesType = .no
            tf.smartInsertDeleteType = .no
            tf.textContentType = .oneTimeCode
        } else {
            tf.isSecureTextEntry = false
            tf.keyboardType = .default
            tf.autocorrectionType = .default
            tf.autocapitalizationType = .sentences
            tf.spellCheckingType = .default
        }
    }

    final class Coordinator: NSObject, UITextFieldDelegate {
        var parent: RemoteBackspaceAwareTextField

        init(parent: RemoteBackspaceAwareTextField) {
            self.parent = parent
        }

        @objc func textDidChange(_ sender: UITextField) {
            guard !parent.isSecurePerKeyMode else { return }
            parent.text = sender.text ?? ""
        }

        func textField(
            _ textField: UITextField,
            shouldChangeCharactersIn range: NSRange,
            replacementString string: String
        ) -> Bool {
            guard parent.isSecurePerKeyMode else { return true }
            if string.isEmpty {
                parent.onEmptyBackspace()
                return false
            }
            for ch in string {
                if ch == "\n" || ch == "\r" {
                    parent.onSubmit()
                } else {
                    parent.onPerKeyCharacter(ch)
                }
            }
            textField.text = ""
            return false
        }

        func textFieldShouldReturn(_ textField: UITextField) -> Bool {
            parent.onSubmit()
            return false
        }
    }
}

private final class BackspaceAwareUITextField: UITextField {
    var onEmptyDeleteBackward: (() -> Void)?

    override func deleteBackward() {
        let wasEmpty = (text ?? "").isEmpty
        super.deleteBackward()
        if wasEmpty {
            onEmptyDeleteBackward?()
        }
    }
}

/// Maps printable ASCII characters directly to canonical `unbezel_proto::KeyCode` names + Shift flag
/// for lock-screen password entry.
enum AsciiKeyCodeMapper {
    static func map(character ch: Character) -> (code: String, shift: Bool)? {
        switch ch {
        case "a"..."z":
            return ("Key\(ch.uppercased())", false)
        case "A"..."Z":
            return ("Key\(ch)", true)
        case "0"..."9":
            return ("Digit\(ch)", false)
        case " ": return ("Space", false)
        case "-": return ("Minus", false)
        case "_": return ("Minus", true)
        case "=": return ("Equal", false)
        case "+": return ("Equal", true)
        case "[": return ("BracketLeft", false)
        case "{": return ("BracketLeft", true)
        case "]": return ("BracketRight", false)
        case "}": return ("BracketRight", true)
        case "\\": return ("Backslash", false)
        case "|": return ("Backslash", true)
        case ";": return ("Semicolon", false)
        case ":": return ("Semicolon", true)
        case "'": return ("Quote", false)
        case "\"": return ("Quote", true)
        case "`": return ("Grave", false)
        case "~": return ("Grave", true)
        case ",": return ("Comma", false)
        case "<": return ("Comma", true)
        case ".": return ("Period", false)
        case ">": return ("Period", true)
        case "/": return ("Slash", false)
        case "?": return ("Slash", true)
        case "!": return ("Digit1", true)
        case "@": return ("Digit2", true)
        case "#": return ("Digit3", true)
        case "$": return ("Digit4", true)
        case "%": return ("Digit5", true)
        case "^": return ("Digit6", true)
        case "&": return ("Digit7", true)
        case "*": return ("Digit8", true)
        case "(": return ("Digit9", true)
        case ")": return ("Digit0", true)
        default:
            return nil
        }
    }
}

// MARK: - Enhanced Collapsible Shortcut Bar (Sticky Modifiers + Launcher + TaskMgr + Arrows + F1-F12 + Emergency Release)

struct RemoteShortcutBarView: View {
    let isTargetMac: Bool
    let canInteract: Bool
    let stickyModifiers: Set<String>
    let onToggleStickyModifier: (String) -> Void
    let onSendKey: (String) -> Void
    let onSendChord: ([String], String) -> Void
    let onEmergencyReleaseAll: () -> Void

    @State private var showFunctionKeys = false

    var body: some View {
        VStack(spacing: 0) {
            if showFunctionKeys {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 6) {
                        ForEach(1...12, id: \.self) { num in
                            keyPill("F\(num)", code: "F\(num)")
                        }
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 5)
                }
                .background(Color(hex: 0x101520).opacity(0.95))
                .overlay(alignment: .bottom) {
                    Rectangle().fill(StagePalette.border.opacity(0.5)).frame(height: 1)
                }
            }

            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    keyPill("Esc", code: "Escape")
                    keyPill("Tab", code: "Tab")

                    stickyPill(isTargetMac ? "Cmd" : "Ctrl", code: isTargetMac ? "MetaLeft" : "ControlLeft")
                    stickyPill(isTargetMac ? "Ctrl" : "Win", code: isTargetMac ? "ControlLeft" : "MetaLeft")
                    stickyPill(isTargetMac ? "Option" : "Alt", code: "AltLeft")
                    stickyPill("Shift", code: "ShiftLeft")

                    // Launcher (Cmd+Space on Mac / Win key on Windows)
                    if isTargetMac {
                        chordPill("启动器", modifiers: ["MetaLeft"], key: "Space")
                    } else {
                        keyPill("Win", code: "MetaLeft")
                    }

                    // Switch app
                    chordPill(
                        isTargetMac ? "Cmd+Tab" : "Alt+Tab",
                        modifiers: [isTargetMac ? "MetaLeft" : "AltLeft"],
                        key: "Tab"
                    )

                    // Task Manager / Force Quit
                    chordPill(
                        isTargetMac ? "强制退出" : "任务管理器",
                        modifiers: isTargetMac ? ["MetaLeft", "AltLeft"] : ["ControlLeft", "ShiftLeft"],
                        key: "Escape"
                    )

                    chordPill("复制", modifiers: [isTargetMac ? "MetaLeft" : "ControlLeft"], key: "KeyC")
                    chordPill("粘贴", modifiers: [isTargetMac ? "MetaLeft" : "ControlLeft"], key: "KeyV")
                    chordPill("撤销", modifiers: [isTargetMac ? "MetaLeft" : "ControlLeft"], key: "KeyZ")

                    keyPill("←", code: "ArrowLeft")
                    keyPill("↑", code: "ArrowUp")
                    keyPill("↓", code: "ArrowDown")
                    keyPill("→", code: "ArrowRight")

                    Button {
                        withAnimation(.easeOut(duration: 0.16)) {
                            showFunctionKeys.toggle()
                        }
                    } label: {
                        Text("F1–F12")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.white)
                            .padding(.horizontal, 11)
                            .frame(minHeight: 34)
                            .background(showFunctionKeys ? unbezelCobalt : StagePalette.control, in: RoundedRectangle(cornerRadius: 8))
                            .overlay {
                                RoundedRectangle(cornerRadius: 8)
                                    .strokeBorder(showFunctionKeys ? unbezelCobalt : StagePalette.border)
                            }
                            .frame(minHeight: 42)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)

                    chordPill(
                        "锁屏",
                        modifiers: isTargetMac ? ["ControlLeft", "MetaLeft"] : ["MetaLeft"],
                        key: isTargetMac ? "KeyQ" : "KeyL"
                    )
                    chordPill("Ctrl+Alt+Del", modifiers: ["ControlLeft", "AltLeft"], key: "Delete")

                    Button(action: onEmergencyReleaseAll) {
                        Label("释键", systemImage: "exclamationmark.arrow.circlepath")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(StagePalette.warn)
                            .padding(.horizontal, 11)
                            .frame(minHeight: 34)
                            .background(StagePalette.warn.opacity(0.14), in: RoundedRectangle(cornerRadius: 8))
                            .overlay {
                                RoundedRectangle(cornerRadius: 8).strokeBorder(StagePalette.warn.opacity(0.45))
                            }
                            .frame(minHeight: 42)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("紧急释放全部按键")
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 4)
            }
            .background(Color(hex: 0x121722).opacity(0.95))
            .overlay(alignment: .top) {
                Rectangle().fill(StagePalette.border.opacity(0.6)).frame(height: 1)
            }
        }
    }

    private func stickyPill(_ title: String, code: String) -> some View {
        let active = stickyModifiers.contains(code)
        return Button {
            onToggleStickyModifier(code)
        } label: {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.white)
                .padding(.horizontal, 11)
                .frame(minWidth: 42, minHeight: 34)
                .background(active ? unbezelCobalt : StagePalette.control, in: RoundedRectangle(cornerRadius: 8))
                .overlay {
                    RoundedRectangle(cornerRadius: 8)
                        .strokeBorder(active ? unbezelCobalt : StagePalette.border)
                }
                .frame(minHeight: 42)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!canInteract)
        .opacity(canInteract ? 1 : 0.45)
        .accessibilityAddTraits(active ? .isSelected : [])
    }

    private func keyPill(_ title: String, code: String) -> some View {
        Button {
            onSendKey(code)
        } label: {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.white)
                .padding(.horizontal, 11)
                .frame(minWidth: 40, minHeight: 34)
                .background(StagePalette.control, in: RoundedRectangle(cornerRadius: 8))
                .overlay { RoundedRectangle(cornerRadius: 8).strokeBorder(StagePalette.border) }
                .frame(minHeight: 42)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!canInteract)
        .opacity(canInteract ? 1 : 0.45)
    }

    private func chordPill(_ title: String, modifiers: [String], key: String) -> some View {
        Button {
            onSendChord(modifiers, key)
        } label: {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.white)
                .padding(.horizontal, 11)
                .frame(minWidth: 42, minHeight: 34)
                .background(StagePalette.control, in: RoundedRectangle(cornerRadius: 8))
                .overlay { RoundedRectangle(cornerRadius: 8).strokeBorder(StagePalette.border) }
                .frame(minHeight: 42)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!canInteract)
        .opacity(canInteract ? 1 : 0.45)
    }
}
