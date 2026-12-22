import SwiftUI

/// Screen of the device chosen on the devices page.
struct RemoteView: View {
    @EnvironmentObject private var store: UnbezelStore
    @Environment(\.dismiss) private var dismiss
    @State private var rightClickMode = false
    @State private var typing = false
    @State private var gestureOriginRoute: String?
    @State private var gestureOriginFrameSeq: UInt64 = 0
    @FocusState private var textFocused: Bool

    private var remote: RemoteUiSnapshot { store.snapshot.remote }
    private var canInteract: Bool { store.canInteractWithRemote }

    var body: some View {
        VStack(spacing: 0) {
            header
            screen.frame(maxWidth: .infinity, maxHeight: .infinity).padding(.horizontal, 10)
            hint
            if !remote.viewOnly {
                if typing { textRow }
                controls
            }
        }
        .background(StagePalette.background.ignoresSafeArea())
        .tint(unbezelCobalt)
        .preferredColorScheme(.dark)
        .onChange(of: remote.viewTarget) { _ in typing = false }
    }

    private var status: String {
        if !remote.canPreview { return "设备已断开" }
        if remote.isLoading { return "正在读取画面…" }
        if canInteract { return "可操作" }
        return store.remoteScreenshot == nil ? "尚未读取画面" : "仅查看"
    }

    private var header: some View {
        HStack(spacing: 4) {
            Button { dismiss() } label: {
                Image(systemName: "chevron.left").frame(width: 44, height: 44).contentShape(Rectangle())
            }
            .accessibilityLabel("返回")
            VStack(alignment: .leading, spacing: 1) {
                Text(remote.canPreview ? remote.viewTargetLabel : "设备画面").font(.headline).lineLimit(1)
                Text(status).font(.caption).foregroundStyle(canInteract ? StagePalette.ok : StagePalette.muted)
            }
            Spacer(minLength: 0)
            Button { store.refreshRemoteScreenshot() } label: {
                Group {
                    if remote.isLoading { ProgressView().tint(.white) } else { Image(systemName: "arrow.clockwise") }
                }
                .frame(width: 44, height: 44)
                .contentShape(Rectangle())
            }
            .disabled(!remote.canPreview || remote.isLoading)
            .accessibilityLabel("刷新画面")
        }
        .font(.body.weight(.semibold))
        .foregroundStyle(.white)
        .padding(.horizontal, 6)
        .frame(minHeight: 56)
    }

    @ViewBuilder
    private var screen: some View {
        if let image = store.remoteScreenshot, let route = store.remoteScreenshotRoute {
            picture(image, route: route, seq: store.remoteScreenshotFrameSeq)
        } else {
            VStack(spacing: 12) {
                Image(systemName: "display").font(.system(size: 38))
                Text(remote.canPreview
                    ? (remote.isLoading ? "正在读取画面…" : "点右上角刷新，重新读取画面")
                    : "设备已断开，请返回重新选择")
                    .font(.subheadline)
                    .multilineTextAlignment(.center)
            }
            .foregroundStyle(StagePalette.muted)
        }
    }

    /// The view has the picture's own shape, so a tap maps straight to the remote screen.
    private func picture(_ image: UIImage, route: String, seq: UInt64) -> some View {
        GeometryReader { geo in
            Image(uiImage: image)
                .resizable()
                .frame(width: geo.size.width, height: geo.size.height)
                .contentShape(Rectangle())
                .gesture(
                    DragGesture(minimumDistance: 0)
                        .onChanged { _ in
                            if gestureOriginRoute == nil {
                                gestureOriginRoute = route
                                gestureOriginFrameSeq = seq
                            }
                        }
                        .onEnded { value in
                            defer {
                                gestureOriginRoute = nil
                                gestureOriginFrameSeq = 0
                            }
                            guard gestureOriginRoute == route, gestureOriginFrameSeq == seq, seq > 0 else { return }
                            store.sendRemoteClick(
                                expectedRoute: route,
                                frameSeq: seq,
                                normalizedX: value.location.x / max(geo.size.width, 1),
                                normalizedY: value.location.y / max(geo.size.height, 1),
                                button: rightClickMode ? 1 : 0,
                                count: 1
                            )
                        }
                )
        }
        .id("\(route)-\(seq)")
        .aspectRatio(max(image.size.width, 1) / max(image.size.height, 1), contentMode: .fit)
        .clipShape(RoundedRectangle(cornerRadius: 8))
        .accessibilityLabel("远端设备画面")
    }

    private var hint: some View {
        let error = remote.error ?? ""
        return Text(error.isEmpty ? remote.accessHint : error)
            .font(.caption)
            .foregroundStyle(error.isEmpty ? StagePalette.muted : StagePalette.warn)
            .multilineTextAlignment(.center)
            .padding(.horizontal, 16)
            .padding(.vertical, 10)
    }

    private var textRow: some View {
        HStack(spacing: 8) {
            TextField("输入文字，发送到这台设备", text: $store.remoteTypeInput)
                .focused($textFocused)
                .submitLabel(.send)
                .onSubmit {
                    store.sendRemoteText()
                    textFocused = true
                }
                .padding(.horizontal, 12)
                .frame(minHeight: 46)
                .background(StagePalette.control, in: RoundedRectangle(cornerRadius: 10))
                .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(StagePalette.border) }
            Button("发送") { store.sendRemoteText() }
                .buttonStyle(ActionButtonStyle(primary: true))
                .fixedSize()
                .disabled(!canInteract || store.remoteTypeInput.isEmpty)
        }
        .padding(.horizontal, 14)
        .padding(.bottom, 10)
        .onAppear { textFocused = true }
    }

    private var controls: some View {
        HStack(spacing: 8) {
            control("上滚", "arrow.up", enabled: canInteract) { store.sendRemoteScroll(dx: 0, dy: 5) }
            control("下滚", "arrow.down", enabled: canInteract) { store.sendRemoteScroll(dx: 0, dy: -5) }
            control("右键", "computermouse", on: rightClickMode, enabled: canInteract) { rightClickMode.toggle() }
            control("键盘", "keyboard", on: typing, enabled: canInteract || typing) { typing.toggle() }
        }
        .padding(.horizontal, 14)
        .padding(.bottom, 14)
    }

    /// `on` marks a mode that is currently active.
    private func control(
        _ title: String,
        _ icon: String,
        on: Bool = false,
        enabled: Bool,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            HStack(spacing: 5) {
                Image(systemName: icon)
                Text(title)
            }
            .font(.subheadline.weight(.semibold))
            .lineLimit(1)
            .minimumScaleFactor(0.7)
            .foregroundStyle(.white)
            .frame(maxWidth: .infinity, minHeight: 46)
            .background(on ? unbezelCobalt : StagePalette.control, in: RoundedRectangle(cornerRadius: 10))
            .overlay {
                RoundedRectangle(cornerRadius: 10).strokeBorder(on ? unbezelCobalt : StagePalette.border)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!enabled)
        .opacity(enabled ? 1 : 0.5)
        .accessibilityAddTraits(on ? .isSelected : [])
    }
}
