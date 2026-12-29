import CoreGraphics
import SwiftUI
import UIKit

/// Full-screen Unified Workspace remote viewer for iPhone and iPadOS.
/// Uses dark `#0F131C` stage exclusively here while preserving light theme across the rest of the app.
struct RemoteView: View {
    @EnvironmentObject private var store: UnbezelStore
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.displayScale) private var displayScale

    @State private var showSwitcherBar = true
    @State private var showQualityPopover = false
    @State private var showShortcutBar = false
    @State private var rightClickMode = false
    @State private var loupeMode = false
    @State private var dragLock = false
    @State private var typing = false
    @State private var stickyModifiers: Set<String> = []
    @State private var virtualCursor = CGPoint(x: 0.5, y: 0.5)
    @State private var hardwarePointerActive = false
    @State private var loupeAnchorNormalized: CGPoint?
    @State private var loupeFingerPointInImage: CGPoint?
    @State private var viewportSize: CGSize = .zero
    @State private var autoFallbackRequestedKey: String = ""
    @FocusState private var textFocused: Bool

    private var remote: RemoteUiSnapshot { store.snapshot.remote }
    private var stream: RemoteStreamUiSnapshot { remote.stream }
    private var switcherItems: [WorkspaceSwitcherItemUi] { store.snapshot.workspaceSwitcher }
    private var canInteract: Bool { store.canInteractWithRemote }
    private var isTrackpadMode: Bool { stream.pointerMode == "trackpad" }

    private var activeTargetPlatformKind: String {
        if let active = switcherItems.first(where: \.active) {
            return active.platformKind
        }
        if let target = remote.viewTarget,
           let member = store.snapshot.personal.members.first(where: { $0.route == target }) {
            return member.platformKind
        }
        return "other"
    }

    private var isTargetMac: Bool { activeTargetPlatformKind == "mac" }

    private var statusText: String {
        if !remote.controlStatusLabel.isEmpty {
            return remote.controlStatusLabel
        }
        if !remote.canPreview { return "设备已断开" }
        if stream.waking { return "正在唤醒远端屏幕…" }
        if stream.connecting { return "正在接通工作区…" }
        if remote.isLoading { return "正在读取画面…" }
        if canInteract { return "可控制" }
        return store.remoteScreenshot == nil ? "尚未读取画面" : "仅查看"
    }

    private var telemetryPillText: String {
        if stream.active {
            let fpsText = "\(Int(round(stream.fps))) fps"
            let rttText = "\(Int(round(stream.rttMs))) ms"
            if !stream.transport.isEmpty {
                return "\(fpsText) · \(rttText) · \(stream.transport)"
            }
            return "\(fpsText) · \(rttText)"
        }
        return store.remoteScreenshot != nil ? "单帧 · 画质" : "画质"
    }

    var body: some View {
        VStack(spacing: 0) {
            if showSwitcherBar && !switcherItems.isEmpty {
                workspaceSwitcherBar
            }
            header
            stageArea
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .padding(.horizontal, 8)
            if !remote.viewOnly {
                if typing { textRow }
                if showShortcutBar { shortcutBar }
                controlsBar
            } else {
                viewOnlyHint
            }
        }
        .background(StagePalette.background.ignoresSafeArea())
        .tint(unbezelCobalt)
        .preferredColorScheme(.dark)
        .overlay(alignment: .top) {
            if let notice = store.activeNotice {
                UnbezelNoticeBanner(notice: notice) {
                    store.dismissNotice()
                }
                .padding(.horizontal, 14)
                .padding(.top, 10)
                .transition(.move(edge: .top).combined(with: .opacity))
            }
        }
        .animation(.easeOut(duration: 0.18), value: store.activeNotice?.id)
        .onAppear {
            syncRemoteControlLease()
            triggerPngFallbackIfNeeded()
        }
        .onDisappear {
            releaseAllAndStopStream()
        }
        .onChange(of: scenePhase) { phase in
            if phase == .background {
                releaseAllAndStopStream()
            } else if phase == .inactive {
                releaseLocalStickyState(sendReleaseToCore: true)
            } else if phase == .active {
                syncRemoteControlLease()
            }
        }
        .onChange(of: remote.viewTarget) { _ in
            typing = false
            releaseLocalStickyState(sendReleaseToCore: true)
            syncRemoteControlLease()
            triggerPngFallbackIfNeeded()
        }
        .onChange(of: canInteract) { interactive in
            if !interactive {
                typing = false
                releaseLocalStickyState(sendReleaseToCore: true)
            }
            syncRemoteControlLease()
        }
        .onChange(of: typing) { isTyping in
            if isTyping {
                releaseLocalStickyState(sendReleaseToCore: true)
            }
            syncRemoteControlLease()
        }
        .onChange(of: stream.connecting) { _ in triggerPngFallbackIfNeeded() }
        .onChange(of: stream.waking) { _ in triggerPngFallbackIfNeeded() }
        .onChange(of: stream.active) { _ in triggerPngFallbackIfNeeded() }
    }

    // MARK: - Workspace Switcher Strip

    private var workspaceSwitcherBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(switcherItems) { item in
                    Button {
                        switchToWorkspaceItem(item)
                    } label: {
                        HStack(spacing: 6) {
                            Image(systemName: iconForPlatformKind(item.platformKind))
                                .font(.caption.weight(.semibold))
                            Text(item.displayName)
                                .font(.caption.weight(.semibold))
                                .lineLimit(1)
                            if item.screenOff {
                                Image(systemName: "moon.fill")
                                    .font(.system(size: 9))
                                    .foregroundStyle(item.active ? Color.white.opacity(0.9) : StagePalette.muted)
                            } else if !item.online && item.wanReachable {
                                Circle()
                                    .fill(item.active ? Color.white.opacity(0.9) : StagePalette.muted)
                                    .frame(width: 6, height: 6)
                            }
                        }
                        .foregroundStyle(item.active ? Color.white : Color.white.opacity(0.85))
                        .padding(.horizontal, 12)
                        .frame(minHeight: 36)
                        .background(
                            item.active ? unbezelCobalt : StagePalette.control,
                            in: Capsule()
                        )
                        .overlay {
                            if !item.active {
                                Capsule().strokeBorder(StagePalette.border, lineWidth: 1)
                            }
                        }
                        .frame(minHeight: 44)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("切换至 \(item.displayName)")
                    .accessibilityValue(item.active ? "当前工作区" : item.statusText)
                    .accessibilityAddTraits(item.active ? .isSelected : [])
                }
            }
            .padding(.horizontal, 10)
        }
        .frame(minHeight: 46)
        .background(StagePalette.background)
        .overlay(alignment: .bottom) {
            Rectangle().fill(StagePalette.border.opacity(0.6)).frame(height: 1)
        }
    }

    // MARK: - Top Header

    private var header: some View {
        HStack(spacing: 4) {
            Button {
                exitViewer()
            } label: {
                Image(systemName: "chevron.left")
                    .font(.body.weight(.semibold))
                    .frame(width: 44, height: 44)
                    .contentShape(Rectangle())
            }
            .accessibilityLabel("返回")

            VStack(alignment: .leading, spacing: 1) {
                Text(remote.canPreview ? remote.viewTargetLabel : "工作空间画面")
                    .font(.subheadline.weight(.semibold))
                    .lineLimit(1)
                Text(statusText)
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(statusText == "可控制" ? StagePalette.ok : StagePalette.muted)
                    .lineLimit(1)
            }

            Spacer(minLength: 4)

            if remote.monitorCount > 1 {
                Menu {
                    ForEach(0..<remote.monitorCount, id: \.self) { idx in
                        Button {
                            selectDisplay(UInt32(idx))
                        } label: {
                            if stream.displayIndex == UInt32(idx) {
                                Label("显示器 \(idx + 1)", systemImage: "checkmark")
                            } else {
                                Text("显示器 \(idx + 1)")
                            }
                        }
                    }
                } label: {
                    HStack(spacing: 4) {
                        Image(systemName: "display.2")
                            .font(.caption)
                        Text("屏 \(stream.displayIndex + 1)")
                            .font(.caption.weight(.semibold))
                    }
                    .foregroundStyle(.white)
                    .padding(.horizontal, 10)
                    .frame(minHeight: 34)
                    .background(StagePalette.control, in: Capsule())
                    .overlay { Capsule().strokeBorder(StagePalette.border) }
                    .frame(minHeight: 44)
                    .contentShape(Rectangle())
                }
                .accessibilityLabel("切换远端显示器")
            }

            if remote.targetScreenOff {
                Button {
                    let target = remote.viewTarget ?? remote.viewTargetFingerprint
                    store.wakeRemoteDisplay(target: target, openStream: true)
                } label: {
                    HStack(spacing: 4) {
                        Image(systemName: "sun.max.fill")
                            .font(.caption)
                        Text("唤醒")
                            .font(.caption.weight(.semibold))
                    }
                    .foregroundStyle(.white)
                    .padding(.horizontal, 10)
                    .frame(minHeight: 34)
                    .background(unbezelCobalt, in: Capsule())
                    .frame(minHeight: 44)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("唤醒远端屏幕")
            }

            Button {
                store.setStreamAudioMuted(!stream.audioMuted)
            } label: {
                let mutedOrUnsupported = !stream.audioSupported || stream.audioMuted
                Image(systemName: mutedOrUnsupported ? "speaker.slash.fill" : "speaker.wave.2.fill")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(mutedOrUnsupported ? StagePalette.muted.opacity(stream.audioSupported ? 1.0 : 0.45) : Color.white)
                    .frame(width: 44, height: 44)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(!stream.audioSupported)
            .accessibilityLabel(!stream.audioSupported ? "移动端暂不支持远端声音" : (stream.audioMuted ? "开启远端声音" : "静音"))

            Button {
                showQualityPopover = true
            } label: {
                Text(telemetryPillText)
                    .font(.system(.caption2, design: .monospaced).weight(.semibold))
                    .foregroundStyle(.white)
                    .lineLimit(1)
                    .padding(.horizontal, 10)
                    .frame(minHeight: 34)
                    .background(StagePalette.control, in: Capsule())
                    .overlay { Capsule().strokeBorder(StagePalette.border) }
                    .frame(minHeight: 44)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("画质与遥测")
            .popover(isPresented: $showQualityPopover, arrowEdge: .top) {
                RemoteQualityPopover(
                    remote: remote,
                    viewportSize: viewportSize,
                    displayScale: displayScale,
                    onToggleAdaptive: { enabled in
                        let scale = max(displayScale, UIScreen.main.scale, 1.0)
                        let baseSize = (viewportSize.width > 10 && viewportSize.height > 10)
                            ? viewportSize
                            : UIScreen.main.bounds.size
                        let w = UInt32(max(round(baseSize.width), 320))
                        let h = UInt32(max(round(baseSize.height), 320))
                        store.setAdaptiveDisplay(
                            enabled: enabled,
                            width: w,
                            height: h,
                            scaleFactor: Float(scale),
                            displayIndex: stream.displayIndex
                        )
                    },
                    onSelectMode: { mode in
                        store.startRemoteStream(
                            route: remote.viewTarget,
                            mode: mode,
                            displayIndex: stream.displayIndex,
                            enableAudio: stream.audioSupported && !stream.audioMuted
                        )
                    },
                    onSelectDisplay: { idx in
                        selectDisplay(idx)
                    },
                    onToggleAudio: {
                        store.setStreamAudioMuted(!stream.audioMuted)
                    },
                    onRefreshPng: {
                        store.refreshRemoteScreenshot()
                        showQualityPopover = false
                    },
                    onWake: {
                        let target = remote.viewTarget ?? remote.viewTargetFingerprint
                        store.wakeRemoteDisplay(target: target, openStream: true)
                        showQualityPopover = false
                    },
                    onReleaseAllInput: {
                        releaseLocalStickyState(sendReleaseToCore: true)
                        showQualityPopover = false
                    }
                )
            }
        }
        .foregroundStyle(.white)
        .padding(.horizontal, 6)
        .frame(minHeight: 52)
    }

    // MARK: - Main Remote Screen Stage

    private var stageArea: some View {
        GeometryReader { outerGeo in
            ZStack {
                Color.clear
                    .onAppear { viewportSize = outerGeo.size }
                    .onChange(of: outerGeo.size) { viewportSize = $0 }

                if let image = store.remoteScreenshot, let route = store.remoteScreenshotRoute {
                    remoteImageSurface(image: image, route: route)
                } else if !stream.connecting && !stream.waking {
                    emptyStagePlaceholder
                }

                if stream.connecting || stream.waking {
                    transitionOverlay
                }
            }
            .frame(width: outerGeo.size.width, height: outerGeo.size.height)
        }
    }

    private func remoteImageSurface(image: UIImage, route: String) -> some View {
        let aspect = max(image.size.width, 1) / max(image.size.height, 1)
        return GeometryReader { geo in
            ZStack(alignment: .topLeading) {
                Image(uiImage: image)
                    .resizable()
                    .interpolation(.medium)
                    .frame(width: geo.size.width, height: geo.size.height)

                if isTrackpadMode && !hardwarePointerActive && !remote.viewOnly {
                    Circle()
                        .fill(unbezelCobalt)
                        .frame(width: 14, height: 14)
                        .overlay { Circle().strokeBorder(Color.white, lineWidth: 2) }
                        .shadow(color: Color.black.opacity(0.45), radius: 3, y: 1)
                        .position(
                            x: virtualCursor.x * geo.size.width,
                            y: virtualCursor.y * geo.size.height
                        )
                        .allowsHitTesting(false)
                }

                RemoteInputSurfaceView(
                    isInteractive: canInteract,
                    isTrackpadMode: isTrackpadMode,
                    rightClickMode: rightClickMode,
                    loupeModeToggle: loupeMode,
                    dragLock: dragLock,
                    isTyping: typing,
                    isUspLive: store.remoteScreenshotIsUspLive,
                    virtualCursor: virtualCursor,
                    onVirtualCursorChanged: { pt in
                        virtualCursor = pt
                    },
                    onHardwarePointerStateChanged: { active in
                        if hardwarePointerActive != active {
                            hardwarePointerActive = active
                        }
                    },
                    onLoupeChanged: { normPt, fingerPt in
                        loupeAnchorNormalized = normPt
                        loupeFingerPointInImage = fingerPt
                    },
                    onPointerMove: { nx, ny in
                        store.sendPointerMove(normalizedX: nx, normalizedY: ny)
                    },
                    onMouseButton: { nx, ny, button, down in
                        store.sendMouseButton(normalizedX: nx, normalizedY: ny, button: button, down: down)
                    },
                    onFallbackTap: { nx, ny, button, count in
                        store.sendRemoteClick(
                            expectedRoute: route,
                            frameSeq: store.activeRemoteFrameSeq,
                            normalizedX: CGFloat(nx),
                            normalizedY: CGFloat(ny),
                            button: button,
                            count: count
                        )
                    },
                    onScroll: { nx, ny, dx, dy in
                        if store.remoteScreenshotIsUspLive {
                            store.sendHotPathScroll(normalizedX: nx, normalizedY: ny, dx: dx, dy: dy)
                        } else {
                            store.sendRemoteScroll(dx: dx, dy: dy)
                        }
                    },
                    onKey: { code, down in
                        store.sendRemoteKey(code: code, down: down)
                    },
                    onSetDragLock: { locked in
                        setDragLock(locked)
                    },
                    onOptionSpace: {
                        handleOptionSpace()
                    },
                    onDoubleEscape: {
                        exitViewer()
                    }
                )
                .frame(width: geo.size.width, height: geo.size.height)

                if let normPt = loupeAnchorNormalized, let fingerPt = loupeFingerPointInImage {
                    PrecisionLoupeView(
                        image: image,
                        normalizedPoint: normPt,
                        fingerPoint: fingerPt,
                        containerSize: geo.size
                    )
                    .allowsHitTesting(false)
                }
            }
        }
        .aspectRatio(aspect, contentMode: .fit)
        .clipShape(RoundedRectangle(cornerRadius: 8))
        .accessibilityLabel("远端设备画面")
    }

    private var transitionOverlay: some View {
        let label = stream.transitionLabel.isEmpty
            ? (stream.waking ? "正在唤醒远端屏幕…" : "正在接通工作区…")
            : stream.transitionLabel
        return ZStack {
            StagePalette.background.opacity(0.82)
                .ignoresSafeArea()
            VStack(spacing: 14) {
                ProgressView()
                    .controlSize(.large)
                    .tint(unbezelCobalt)
                Text(remote.viewTargetLabel)
                    .font(.headline)
                    .foregroundStyle(.white)
                    .lineLimit(1)
                Text(label)
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(Color.white.opacity(0.9))
                Text("按 Esc × 2 或点击下方按钮可取消")
                    .font(.caption)
                    .foregroundStyle(StagePalette.muted)
                Button {
                    exitViewer()
                } label: {
                    Text("取消")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(.white)
                        .padding(.horizontal, 28)
                        .frame(minHeight: 44)
                        .background(StagePalette.control, in: Capsule())
                        .overlay { Capsule().strokeBorder(StagePalette.border) }
                }
                .buttonStyle(.plain)
                .padding(.top, 4)
            }
            .padding(24)
            .frame(maxWidth: 320)
            .background(StagePalette.control.opacity(0.95), in: RoundedRectangle(cornerRadius: 18))
            .overlay { RoundedRectangle(cornerRadius: 18).strokeBorder(StagePalette.border) }
        }
    }

    private var emptyStagePlaceholder: some View {
        VStack(spacing: 14) {
            Image(systemName: remote.targetScreenOff ? "moon.zzz.fill" : "display")
                .font(.system(size: 38))
                .foregroundStyle(StagePalette.muted)
            if let err = remote.error, !err.isEmpty {
                Text(err)
                    .font(.subheadline)
                    .foregroundStyle(StagePalette.warn)
                    .multilineTextAlignment(.center)
                    .padding(.horizontal, 20)
            } else {
                Text(
                    remote.canPreview
                        ? (remote.isLoading ? "正在读取画面…" : "暂未收到远端画面")
                        : "设备已断开，请切换其他工作区或返回重新选择"
                )
                .font(.subheadline)
                .foregroundStyle(StagePalette.muted)
                .multilineTextAlignment(.center)
                .padding(.horizontal, 20)
            }
            HStack(spacing: 10) {
                if remote.targetScreenOff {
                    Button {
                        let target = remote.viewTarget ?? remote.viewTargetFingerprint
                        store.wakeRemoteDisplay(target: target, openStream: true)
                    } label: {
                        Label("唤醒屏幕", systemImage: "sun.max.fill")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(.white)
                            .padding(.horizontal, 16)
                            .frame(minHeight: 44)
                            .background(unbezelCobalt, in: RoundedRectangle(cornerRadius: 10))
                    }
                    .buttonStyle(.plain)
                } else if let retryTarget = remote.viewTarget ?? remote.viewTargetFingerprint {
                    Button {
                        store.switchWorkspaceTarget(retryTarget)
                    } label: {
                        Label("重试连接", systemImage: "arrow.clockwise")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(.white)
                            .padding(.horizontal, 16)
                            .frame(minHeight: 44)
                            .background(unbezelCobalt, in: RoundedRectangle(cornerRadius: 10))
                    }
                    .buttonStyle(.plain)
                }
                if remote.canPreview {
                    Button {
                        store.refreshRemoteScreenshot()
                    } label: {
                        Text("单帧刷新")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(.white)
                            .padding(.horizontal, 16)
                            .frame(minHeight: 44)
                            .background(StagePalette.control, in: RoundedRectangle(cornerRadius: 10))
                            .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(StagePalette.border) }
                    }
                    .buttonStyle(.plain)
                }
            }
        }
    }

    private var viewOnlyHint: some View {
        let error = remote.error ?? ""
        return Text(error.isEmpty ? remote.accessHint : error)
            .font(.caption)
            .foregroundStyle(error.isEmpty ? StagePalette.muted : StagePalette.warn)
            .multilineTextAlignment(.center)
            .padding(.horizontal, 16)
            .padding(.vertical, 12)
    }

    // MARK: - On-Demand Text Input Capsule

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
                .frame(minHeight: 44)
                .background(StagePalette.control, in: RoundedRectangle(cornerRadius: 10))
                .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(StagePalette.border) }

            Button("发送") {
                store.sendRemoteText()
            }
            .buttonStyle(ActionButtonStyle(primary: true))
            .fixedSize()
            .disabled(!canInteract || store.remoteTypeInput.isEmpty)
        }
        .padding(.horizontal, 12)
        .padding(.top, 6)
        .padding(.bottom, 6)
        .onAppear { textFocused = true }
    }

    // MARK: - Collapsible Shortcut Bar

    private var shortcutBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 6) {
                shortcutKeyPill("Esc", code: "Escape")
                shortcutKeyPill("Tab", code: "Tab")

                stickyModifierPill(isTargetMac ? "Cmd" : "Ctrl", code: isTargetMac ? "MetaLeft" : "ControlLeft")
                stickyModifierPill(isTargetMac ? "Ctrl" : "Win", code: isTargetMac ? "ControlLeft" : "MetaLeft")
                stickyModifierPill(isTargetMac ? "Option" : "Alt", code: "AltLeft")
                stickyModifierPill("Shift", code: "ShiftLeft")

                shortcutChordPill(
                    isTargetMac ? "Cmd+Tab" : "Alt+Tab",
                    modifiers: [isTargetMac ? "MetaLeft" : "AltLeft"],
                    key: "Tab"
                )
                shortcutChordPill("复制", modifiers: [isTargetMac ? "MetaLeft" : "ControlLeft"], key: "KeyC")
                shortcutChordPill("粘贴", modifiers: [isTargetMac ? "MetaLeft" : "ControlLeft"], key: "KeyV")
                shortcutChordPill("撤销", modifiers: [isTargetMac ? "MetaLeft" : "ControlLeft"], key: "KeyZ")
                shortcutChordPill(
                    "锁屏",
                    modifiers: isTargetMac ? ["ControlLeft", "MetaLeft"] : ["MetaLeft"],
                    key: isTargetMac ? "KeyQ" : "KeyL"
                )
                shortcutChordPill("Ctrl+Alt+Del", modifiers: ["ControlLeft", "AltLeft"], key: "Delete")

                shortcutKeyPill("←", code: "ArrowLeft")
                shortcutKeyPill("↑", code: "ArrowUp")
                shortcutKeyPill("↓", code: "ArrowDown")
                shortcutKeyPill("→", code: "ArrowRight")
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 4)
        }
        .background(StagePalette.background)
        .overlay(alignment: .top) {
            Rectangle().fill(StagePalette.border.opacity(0.6)).frame(height: 1)
        }
    }

    private func stickyModifierPill(_ title: String, code: String) -> some View {
        let active = stickyModifiers.contains(code)
        return Button {
            toggleStickyModifier(code)
        } label: {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.white)
                .padding(.horizontal, 12)
                .frame(minWidth: 44, minHeight: 36)
                .background(active ? unbezelCobalt : StagePalette.control, in: RoundedRectangle(cornerRadius: 8))
                .overlay {
                    RoundedRectangle(cornerRadius: 8)
                        .strokeBorder(active ? unbezelCobalt : StagePalette.border)
                }
                .frame(minHeight: 44)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!canInteract)
        .opacity(canInteract ? 1 : 0.45)
        .accessibilityAddTraits(active ? .isSelected : [])
    }

    private func shortcutKeyPill(_ title: String, code: String) -> some View {
        Button {
            sendSingleShortcutKey(code)
        } label: {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.white)
                .padding(.horizontal, 12)
                .frame(minWidth: 44, minHeight: 36)
                .background(StagePalette.control, in: RoundedRectangle(cornerRadius: 8))
                .overlay { RoundedRectangle(cornerRadius: 8).strokeBorder(StagePalette.border) }
                .frame(minHeight: 44)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!canInteract)
        .opacity(canInteract ? 1 : 0.45)
    }

    private func shortcutChordPill(_ title: String, modifiers: [String], key: String) -> some View {
        Button {
            releaseStickyModifiersOnly()
            store.sendRemoteHotkey(modifiers: modifiers, key: key)
        } label: {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.white)
                .padding(.horizontal, 12)
                .frame(minWidth: 44, minHeight: 36)
                .background(StagePalette.control, in: RoundedRectangle(cornerRadius: 8))
                .overlay { RoundedRectangle(cornerRadius: 8).strokeBorder(StagePalette.border) }
                .frame(minHeight: 44)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!canInteract)
        .opacity(canInteract ? 1 : 0.45)
    }

    // MARK: - Bottom Phone & Tablet Touch Toolbar

    private var controlsBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                toolbarButton(
                    isTrackpadMode ? "虚拟触控板" : "直接触控",
                    icon: isTrackpadMode ? "rectangle.and.hand.point.up.left.filled" : "hand.tap",
                    on: isTrackpadMode,
                    enabled: true
                ) {
                    setDragLock(false)
                    store.setPointerMode(isTrackpadMode ? "direct" : "trackpad")
                }

                if isTrackpadMode {
                    toolbarButton(
                        "拖曳锁定",
                        icon: dragLock ? "lock.fill" : "lock.open",
                        on: dragLock,
                        enabled: canInteract || dragLock
                    ) {
                        setDragLock(!dragLock)
                    }
                } else {
                    toolbarButton(
                        "精准放大镜",
                        icon: "magnifyingglass.circle",
                        on: loupeMode,
                        enabled: canInteract || loupeMode
                    ) {
                        loupeMode.toggle()
                    }
                }

                toolbarButton(
                    "右键",
                    icon: "computermouse",
                    on: rightClickMode,
                    enabled: canInteract || rightClickMode
                ) {
                    rightClickMode.toggle()
                }

                toolbarButton(
                    "快捷键栏",
                    icon: "command",
                    on: showShortcutBar,
                    enabled: canInteract || showShortcutBar
                ) {
                    withAnimation(.easeOut(duration: 0.16)) {
                        showShortcutBar.toggle()
                    }
                }

                toolbarButton(
                    "键盘",
                    icon: "keyboard",
                    on: typing,
                    enabled: canInteract || typing
                ) {
                    typing.toggle()
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 8)
        }
        .background(StagePalette.background)
        .overlay(alignment: .top) {
            Rectangle().fill(StagePalette.border.opacity(0.6)).frame(height: 1)
        }
    }

    private func toolbarButton(
        _ title: String,
        icon: String,
        on: Bool = false,
        enabled: Bool,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            HStack(spacing: 5) {
                Image(systemName: icon)
                    .font(.caption.weight(.semibold))
                Text(title)
                    .font(.caption.weight(.semibold))
                    .lineLimit(1)
            }
            .foregroundStyle(.white)
            .padding(.horizontal, 12)
            .frame(minHeight: 44)
            .background(on ? unbezelCobalt : StagePalette.control, in: RoundedRectangle(cornerRadius: 10))
            .overlay {
                RoundedRectangle(cornerRadius: 10)
                    .strokeBorder(on ? unbezelCobalt : StagePalette.border)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!enabled)
        .opacity(enabled ? 1 : 0.45)
        .accessibilityAddTraits(on ? .isSelected : [])
    }

    // MARK: - Actions & Safety Cleanup

    private func selectDisplay(_ idx: UInt32) {
        store.startRemoteStream(
            route: remote.viewTarget,
            mode: stream.mode,
            displayIndex: idx,
            enableAudio: stream.audioSupported && !stream.audioMuted
        )
    }

    private func switchToWorkspaceItem(_ item: WorkspaceSwitcherItemUi) {
        guard !item.active else { return }
        releaseLocalStickyState(sendReleaseToCore: true)
        autoFallbackRequestedKey = ""
        store.switchWorkspaceTarget(item.targetKey)
    }

    private func handleOptionSpace() {
        releaseLocalStickyState(sendReleaseToCore: true)
        if !showSwitcherBar {
            withAnimation(.easeOut(duration: 0.15)) {
                showSwitcherBar = true
            }
            return
        }
        guard switcherItems.count > 1 else { return }
        if let activeIdx = switcherItems.firstIndex(where: \.active) {
            let nextItem = switcherItems[(activeIdx + 1) % switcherItems.count]
            switchToWorkspaceItem(nextItem)
        } else if let first = switcherItems.first {
            switchToWorkspaceItem(first)
        }
    }

    private func toggleStickyModifier(_ code: String) {
        if stickyModifiers.contains(code) {
            stickyModifiers.remove(code)
            store.sendRemoteKey(code: code, down: false)
        } else {
            stickyModifiers.insert(code)
            store.sendRemoteKey(code: code, down: true)
        }
    }

    private func sendSingleShortcutKey(_ code: String) {
        guard canInteract else { return }
        if stickyModifiers.isEmpty {
            store.sendRemoteKey(code: code, down: true)
            store.sendRemoteKey(code: code, down: false)
        } else {
            let mods = Array(stickyModifiers)
            releaseStickyModifiersOnly()
            store.sendRemoteHotkey(modifiers: mods, key: code)
        }
    }

    private func releaseStickyModifiersOnly() {
        let held = stickyModifiers
        stickyModifiers.removeAll()
        for code in held {
            store.sendRemoteKey(code: code, down: false)
        }
    }

    private func setDragLock(_ locked: Bool) {
        if locked == dragLock { return }
        dragLock = locked
        store.sendMouseButton(
            normalizedX: Float(virtualCursor.x),
            normalizedY: Float(virtualCursor.y),
            button: 0,
            down: locked
        )
    }

    private func releaseLocalStickyState(sendReleaseToCore: Bool) {
        if dragLock {
            dragLock = false
            store.sendMouseButton(
                normalizedX: Float(virtualCursor.x),
                normalizedY: Float(virtualCursor.y),
                button: 0,
                down: false
            )
        }
        releaseStickyModifiersOnly()
        loupeAnchorNormalized = nil
        loupeFingerPointInImage = nil
        if sendReleaseToCore {
            store.releaseAllInput()
        }
    }

    private func syncRemoteControlLease() {
        if canInteract, let route = remote.viewTarget {
            store.setRemoteControl(route: route, keyboardCapture: !typing)
        } else {
            store.setRemoteControl(route: nil, keyboardCapture: false)
        }
    }

    private func triggerPngFallbackIfNeeded() {
        guard remote.canPreview,
              let route = remote.viewTarget,
              !stream.active,
              !stream.connecting,
              !stream.waking,
              !remote.isLoading,
              store.remoteScreenshot == nil,
              (remote.error ?? "").isEmpty else {
            return
        }
        let key = "\(route):\(remote.requestSeq)"
        guard autoFallbackRequestedKey != key else { return }
        autoFallbackRequestedKey = key
        store.refreshRemoteScreenshot()
    }

    private func releaseAllAndStopStream() {
        releaseLocalStickyState(sendReleaseToCore: false)
        store.stopRemoteStream()
        store.releaseAllInput()
    }

    private func exitViewer() {
        releaseAllAndStopStream()
        dismiss()
    }
}

// MARK: - Quality & Telemetry Popover

private struct RemoteQualityPopover: View {
    @Environment(\.dismiss) private var dismiss

    let remote: RemoteUiSnapshot
    let viewportSize: CGSize
    let displayScale: CGFloat
    let onToggleAdaptive: (Bool) -> Void
    let onSelectMode: (String) -> Void
    let onSelectDisplay: (UInt32) -> Void
    let onToggleAudio: () -> Void
    let onRefreshPng: () -> Void
    let onWake: () -> Void
    let onReleaseAllInput: () -> Void

    private var stream: RemoteStreamUiSnapshot { remote.stream }

    var body: some View {
        NavigationStack {
            List {
                Section("实时串流遥测") {
                    LabeledContent("状态", value: stream.active ? "USP 实时串流" : "单帧兼容模式")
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
                    let scale = max(displayScale, UIScreen.main.scale, 1.0)
                    let baseSize = (viewportSize.width > 10 && viewportSize.height > 10)
                        ? viewportSize
                        : UIScreen.main.bounds.size
                    let logicalW = Int(max(round(baseSize.width), 320))
                    let logicalH = Int(max(round(baseSize.height), 320))
                    Text("开启后向远端协商贴近本机逻辑视口（\(logicalW)×\(logicalH) pt @\(Int(round(scale)))x）的安全显示模式；断开远控后自动还原。")
                }

                Section("串流模式") {
                    Picker(
                        "画质偏好",
                        selection: Binding(
                            get: {
                                switch stream.mode {
                                case "", "lossless": return "sharp"
                                default: return stream.mode
                                }
                            },
                            set: { onSelectMode($0) }
                        )
                    ) {
                        Text("清晰桌面（推荐）").tag("sharp")
                        Text("智能混合").tag("hybrid")
                        Text("流畅视频").tag("video")
                    }
                    .pickerStyle(.inline)
                    .labelsHidden()
                }

                if remote.monitorCount > 1 {
                    Section("远端显示器") {
                        ForEach(0..<remote.monitorCount, id: \.self) { idx in
                            Button {
                                onSelectDisplay(UInt32(idx))
                            } label: {
                                HStack {
                                    Text("显示器 \(idx + 1)")
                                    Spacer()
                                    if stream.displayIndex == UInt32(idx) {
                                        Image(systemName: "checkmark").foregroundStyle(unbezelCobalt)
                                    }
                                }
                                .frame(minHeight: 44)
                            }
                        }
                    }
                }

                Section("音频与兜底操作") {
                    if stream.audioSupported {
                        Button {
                            onToggleAudio()
                        } label: {
                            Label(
                                stream.audioMuted ? "开启远端声音" : "静音远端声音",
                                systemImage: stream.audioMuted ? "speaker.wave.2.fill" : "speaker.slash.fill"
                            )
                            .frame(minHeight: 44)
                        }
                    } else {
                        Label("远端声音（移动端暂不支持）", systemImage: "speaker.slash.fill")
                            .foregroundStyle(.secondary)
                            .frame(minHeight: 44)
                    }

                    if remote.targetScreenOff {
                        Button {
                            onWake()
                        } label: {
                            Label("唤醒远端屏幕", systemImage: "sun.max.fill")
                                .frame(minHeight: 44)
                        }
                    }

                    Button {
                        onRefreshPng()
                    } label: {
                        Label("手动刷新单帧画面（兜底）", systemImage: "arrow.clockwise")
                            .frame(minHeight: 44)
                    }
                    .disabled(!remote.canPreview)

                    Button(role: .destructive) {
                        onReleaseAllInput()
                    } label: {
                        Label("释放全部按键与鼠标键", systemImage: "escape")
                            .frame(minHeight: 44)
                    }
                }
            }
            .navigationTitle("画质与显示")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("完成") { dismiss() }
                }
            }
        }
        .frame(minWidth: 320, minHeight: 440)
        .preferredColorScheme(.light)
        .tint(unbezelCobalt)
    }
}

// MARK: - 2.2x Circular Precision Loupe

private struct PrecisionLoupeView: View {
    let image: UIImage
    let normalizedPoint: CGPoint
    let fingerPoint: CGPoint
    let containerSize: CGSize

    private let diameter: CGFloat = 124
    private let magnification: CGFloat = 2.2

    private var croppedUIImage: UIImage? {
        guard let cg = image.cgImage else { return nil }
        let pixelW = CGFloat(cg.width)
        let pixelH = CGFloat(cg.height)
        guard pixelW > 1, pixelH > 1, containerSize.width > 1, containerSize.height > 1 else { return nil }

        let pixelsPerPointX = pixelW / containerSize.width
        let pixelsPerPointY = pixelH / containerSize.height
        let cropW = min(pixelW, (diameter / magnification) * pixelsPerPointX)
        let cropH = min(pixelH, (diameter / magnification) * pixelsPerPointY)
        let centerX = normalizedPoint.x * pixelW
        let centerY = normalizedPoint.y * pixelH
        let originX = min(max(0, centerX - cropW / 2), max(0, pixelW - cropW))
        let originY = min(max(0, centerY - cropH / 2), max(0, pixelH - cropH))
        let rect = CGRect(x: originX, y: originY, width: max(cropW, 1), height: max(cropH, 1)).integral
        guard let cropped = cg.cropping(to: rect) else { return nil }
        return UIImage(cgImage: cropped, scale: 1.0, orientation: .up)
    }

    private var loupeCenter: CGPoint {
        let half = diameter / 2
        let clampedX = min(max(half + 8, fingerPoint.x), max(half + 8, containerSize.width - half - 8))
        let preferredY = fingerPoint.y - half - 36
        let y: CGFloat
        if preferredY >= half + 6 {
            y = preferredY
        } else {
            y = min(containerSize.height - half - 6, fingerPoint.y + half + 36)
        }
        return CGPoint(x: clampedX, y: max(half + 6, y))
    }

    var body: some View {
        ZStack {
            if let cropped = croppedUIImage {
                Image(uiImage: cropped)
                    .resizable()
                    .interpolation(.none)
                    .frame(width: diameter, height: diameter)
            } else {
                StagePalette.background
                    .frame(width: diameter, height: diameter)
            }

            // Precision center crosshair
            Path { path in
                let c = diameter / 2
                path.move(to: CGPoint(x: c - 12, y: c))
                path.addLine(to: CGPoint(x: c + 12, y: c))
                path.move(to: CGPoint(x: c, y: c - 12))
                path.addLine(to: CGPoint(x: c, y: c + 12))
            }
            .stroke(Color.white.opacity(0.92), lineWidth: 2)

            Path { path in
                let c = diameter / 2
                path.move(to: CGPoint(x: c - 10, y: c))
                path.addLine(to: CGPoint(x: c + 10, y: c))
                path.move(to: CGPoint(x: c, y: c - 10))
                path.addLine(to: CGPoint(x: c, y: c + 10))
            }
            .stroke(unbezelCobalt, lineWidth: 1)

            Circle()
                .fill(unbezelCobalt)
                .frame(width: 5, height: 5)
                .overlay { Circle().strokeBorder(Color.white, lineWidth: 1) }
        }
        .frame(width: diameter, height: diameter)
        .clipShape(Circle())
        .overlay {
            Circle().strokeBorder(unbezelCobalt, lineWidth: 2.5)
        }
        .overlay {
            Circle().strokeBorder(Color.white.opacity(0.6), lineWidth: 1).padding(2.5)
        }
        .shadow(color: Color.black.opacity(0.55), radius: 10, y: 4)
        .position(loupeCenter)
    }
}

// MARK: - Unified Touch + iPadOS Hardware Keyboard / Mouse / Trackpad Surface

private struct RemoteInputSurfaceView: UIViewRepresentable {
    let isInteractive: Bool
    let isTrackpadMode: Bool
    let rightClickMode: Bool
    let loupeModeToggle: Bool
    let dragLock: Bool
    let isTyping: Bool
    let isUspLive: Bool
    let virtualCursor: CGPoint
    let onVirtualCursorChanged: (CGPoint) -> Void
    let onHardwarePointerStateChanged: (Bool) -> Void
    let onLoupeChanged: (CGPoint?, CGPoint?) -> Void
    let onPointerMove: (Float, Float) -> Void
    let onMouseButton: (Float, Float, UInt8, Bool) -> Void
    let onFallbackTap: (Float, Float, UInt8, UInt8) -> Void
    let onScroll: (Float, Float, Float, Float) -> Void
    let onKey: (String, Bool) -> Void
    let onSetDragLock: (Bool) -> Void
    let onOptionSpace: () -> Void
    let onDoubleEscape: () -> Void

    func makeUIView(context: Context) -> RemoteInputUIView {
        let view = RemoteInputUIView()
        apply(to: view)
        return view
    }

    func updateUIView(_ uiView: RemoteInputUIView, context: Context) {
        apply(to: uiView)
    }

    private func apply(to view: RemoteInputUIView) {
        view.isInteractive = isInteractive
        view.isTrackpadMode = isTrackpadMode
        view.rightClickMode = rightClickMode
        view.loupeModeToggle = loupeModeToggle
        view.dragLock = dragLock
        view.isTyping = isTyping
        view.isUspLive = isUspLive
        view.virtualCursor = virtualCursor
        view.onVirtualCursorChanged = onVirtualCursorChanged
        view.onHardwarePointerStateChanged = onHardwarePointerStateChanged
        view.onLoupeChanged = onLoupeChanged
        view.onPointerMove = onPointerMove
        view.onMouseButton = onMouseButton
        view.onFallbackTap = onFallbackTap
        view.onScroll = onScroll
        view.onKey = onKey
        view.onSetDragLock = onSetDragLock
        view.onOptionSpace = onOptionSpace
        view.onDoubleEscape = onDoubleEscape
        view.syncFirstResponderState()
    }
}

private final class RemoteInputUIView: UIView {
    var isInteractive = false {
        didSet {
            if oldValue && !isInteractive {
                clearAllLocalInputState()
            }
        }
    }
    var isTrackpadMode = false
    var rightClickMode = false
    var loupeModeToggle = false
    var dragLock = false
    var isTyping = false
    var isUspLive = false
    var virtualCursor = CGPoint(x: 0.5, y: 0.5)

    var onVirtualCursorChanged: ((CGPoint) -> Void)?
    var onHardwarePointerStateChanged: ((Bool) -> Void)?
    var onLoupeChanged: ((CGPoint?, CGPoint?) -> Void)?
    var onPointerMove: ((Float, Float) -> Void)?
    var onMouseButton: ((Float, Float, UInt8, Bool) -> Void)?
    var onFallbackTap: ((Float, Float, UInt8, UInt8) -> Void)?
    var onScroll: ((Float, Float, Float, Float) -> Void)?
    var onKey: ((String, Bool) -> Void)?
    var onSetDragLock: ((Bool) -> Void)?
    var onOptionSpace: (() -> Void)?
    var onDoubleEscape: (() -> Void)?

    // Hardware pointer & keyboard state
    private var indirectButtonDown: UInt8?
    private var indirectLastNormalized = CGPoint(x: 0.5, y: 0.5)
    private var didHandleSecondaryInTouches = false
    private var heldHardwareKeys: Set<String> = []
    private var lastEscapeTimestamp: CFTimeInterval = 0

    // Direct touch & virtual trackpad state
    private var directTouchPositions: [UITouch: CGPoint] = [:]
    private var directStartPoint: CGPoint = .zero
    private var directStartTime: CFTimeInterval = 0
    private var directMaxFingerCount: Int = 0
    private var directMovedDistance: CGFloat = 0
    private var directDragButtonDown: UInt8?
    private var loupeActive = false
    private var longPressWorkItem: DispatchWorkItem?
    private var lastDirectTapTime: CFTimeInterval = 0
    private var lastDirectTapPoint: CGPoint = .zero

    override var canBecomeFirstResponder: Bool { !isTyping }

    override init(frame: CGRect) {
        super.init(frame: frame)
        backgroundColor = .clear
        isMultipleTouchEnabled = true
        isUserInteractionEnabled = true
        installHardwareRecognizers()
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    private func installHardwareRecognizers() {
        let hover = UIHoverGestureRecognizer(target: self, action: #selector(handleHover(_:)))
        addGestureRecognizer(hover)

        // Mouse wheel & Magic Trackpad two-finger scroll (indirect scroll events only).
        let scrollPan = UIPanGestureRecognizer(target: self, action: #selector(handleHardwareScroll(_:)))
        scrollPan.allowedScrollTypesMask = .all
        scrollPan.allowedTouchTypes = []
        scrollPan.cancelsTouchesInView = false
        addGestureRecognizer(scrollPan)

        // Secondary mouse click recognizer as explicit iPadOS secondary-button support.
        let secondaryTap = UITapGestureRecognizer(target: self, action: #selector(handleSecondaryTap(_:)))
        secondaryTap.buttonMaskRequired = .secondary
        secondaryTap.allowedTouchTypes = [NSNumber(value: UITouch.TouchType.indirectPointer.rawValue)]
        secondaryTap.cancelsTouchesInView = false
        addGestureRecognizer(secondaryTap)
    }

    func syncFirstResponderState() {
        if isTyping || !isInteractive {
            if isFirstResponder {
                releaseAllHeldHardwareKeys()
                _ = resignFirstResponder()
            }
        } else if window != nil && isInteractive && !isFirstResponder {
            becomeFirstResponder()
        }
    }

    private func clearAllLocalInputState() {
        releaseAllHeldHardwareKeys()
        releaseIndirectButtonIfHeld()
        cancelDirectTouchState()
        didHandleSecondaryInTouches = false
        lastEscapeTimestamp = 0
        lastDirectTapTime = 0
        lastDirectTapPoint = .zero
        directMaxFingerCount = 0
        directMovedDistance = 0
        if isFirstResponder {
            _ = resignFirstResponder()
        }
    }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        if window == nil {
            clearAllLocalInputState()
        } else {
            syncFirstResponderState()
        }
    }

    override func resignFirstResponder() -> Bool {
        releaseAllHeldHardwareKeys()
        return super.resignFirstResponder()
    }

    private func normalizedPoint(for point: CGPoint) -> CGPoint {
        let w = max(bounds.width, 1)
        let h = max(bounds.height, 1)
        return CGPoint(
            x: min(max(point.x / w, 0), 1),
            y: min(max(point.y / h, 0), 1)
        )
    }

    private var effectivePrimaryTouchButton: UInt8 { rightClickMode ? 1 : 0 }

    // MARK: - iPadOS Hardware Pointer Hover / Scroll / Secondary Click

    @objc private func handleHover(_ recognizer: UIHoverGestureRecognizer) {
        guard isInteractive else { return }
        switch recognizer.state {
        case .began, .changed:
            onHardwarePointerStateChanged?(true)
            let pt = normalizedPoint(for: recognizer.location(in: self))
            indirectLastNormalized = pt
            onPointerMove?(Float(pt.x), Float(pt.y))
        case .ended, .cancelled:
            break
        default:
            break
        }
    }

    @objc private func handleHardwareScroll(_ recognizer: UIPanGestureRecognizer) {
        guard isInteractive else { return }
        guard recognizer.state == .began || recognizer.state == .changed else { return }
        onHardwarePointerStateChanged?(true)
        let delta = recognizer.translation(in: self)
        recognizer.setTranslation(.zero, in: self)
        guard abs(delta.x) > 0.01 || abs(delta.y) > 0.01 else { return }
        let loc = normalizedPoint(for: recognizer.location(in: self))
        indirectLastNormalized = loc
        onScroll?(Float(loc.x), Float(loc.y), Float(delta.x / 10.0), Float(delta.y / 10.0))
    }

    @objc private func handleSecondaryTap(_ recognizer: UITapGestureRecognizer) {
        guard isInteractive, recognizer.state == .ended else { return }
        if didHandleSecondaryInTouches {
            didHandleSecondaryInTouches = false
            return
        }
        onHardwarePointerStateChanged?(true)
        let loc = normalizedPoint(for: recognizer.location(in: self))
        indirectLastNormalized = loc
        sendClick(at: loc, button: 1, count: 1)
    }

    // MARK: - Touches (Indirect Mouse/Trackpad + Direct Finger / Virtual Trackpad)

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
        if !isTyping && !isFirstResponder {
            becomeFirstResponder()
        }
        guard isInteractive else { return }

        var directAdded: [UITouch] = []
        for touch in touches {
            if touch.type == .indirectPointer {
                handleIndirectTouchBegan(touch, event: event)
            } else {
                directAdded.append(touch)
            }
        }
        if !directAdded.isEmpty {
            handleDirectTouchesBegan(directAdded)
        }
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
        guard isInteractive else { return }

        var directMoved: [UITouch] = []
        for touch in touches {
            if touch.type == .indirectPointer {
                handleIndirectTouchMoved(touch)
            } else {
                directMoved.append(touch)
            }
        }
        if !directMoved.isEmpty {
            handleDirectTouchesMoved(directMoved)
        }
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
        var directEnded: [UITouch] = []
        for touch in touches {
            if touch.type == .indirectPointer {
                handleIndirectTouchEnded(touch)
            } else {
                directEnded.append(touch)
            }
        }
        if !directEnded.isEmpty {
            handleDirectTouchesEnded(directEnded)
        }
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
        var hasDirect = false
        for touch in touches {
            if touch.type == .indirectPointer {
                releaseIndirectButtonIfHeld()
            } else {
                hasDirect = true
            }
        }
        if hasDirect {
            cancelDirectTouchState()
        }
    }

    private func handleIndirectTouchBegan(_ touch: UITouch, event: UIEvent?) {
        onHardwarePointerStateChanged?(true)
        let pt = normalizedPoint(for: touch.location(in: self))
        indirectLastNormalized = pt
        let mask = event?.buttonMask ?? .primary
        let button: UInt8 = mask.contains(.secondary) ? 1 : 0
        didHandleSecondaryInTouches = (button == 1)
        releaseIndirectButtonIfHeld()
        indirectButtonDown = button
        onPointerMove?(Float(pt.x), Float(pt.y))
        onMouseButton?(Float(pt.x), Float(pt.y), button, true)
    }

    private func handleIndirectTouchMoved(_ touch: UITouch) {
        let pt = normalizedPoint(for: touch.location(in: self))
        indirectLastNormalized = pt
        onPointerMove?(Float(pt.x), Float(pt.y))
    }

    private func handleIndirectTouchEnded(_ touch: UITouch) {
        let pt = normalizedPoint(for: touch.location(in: self))
        indirectLastNormalized = pt
        if let button = indirectButtonDown {
            indirectButtonDown = nil
            onMouseButton?(Float(pt.x), Float(pt.y), button, false)
        }
    }

    private func releaseIndirectButtonIfHeld() {
        if let button = indirectButtonDown {
            indirectButtonDown = nil
            onMouseButton?(Float(indirectLastNormalized.x), Float(indirectLastNormalized.y), button, false)
        }
    }

    // MARK: - Direct Finger & Virtual Trackpad Handling

    private func handleDirectTouchesBegan(_ touches: [UITouch]) {
        onHardwarePointerStateChanged?(false)
        let wasEmpty = directTouchPositions.isEmpty
        for touch in touches {
            directTouchPositions[touch] = touch.location(in: self)
        }
        let count = directTouchPositions.count
        if wasEmpty {
            let firstPt = touches[0].location(in: self)
            directStartPoint = firstPt
            directStartTime = CACurrentMediaTime()
            directMaxFingerCount = count
            directMovedDistance = 0
            directDragButtonDown = nil
            loupeActive = false

            if !isTrackpadMode {
                let norm = normalizedPoint(for: firstPt)
                if loupeModeToggle {
                    loupeActive = true
                    onPointerMove?(Float(norm.x), Float(norm.y))
                    onLoupeChanged?(norm, firstPt)
                } else {
                    scheduleLongPressLoupe(at: firstPt)
                }
            } else if loupeModeToggle {
                loupeActive = true
                let fingerPt = CGPoint(x: virtualCursor.x * bounds.width, y: virtualCursor.y * bounds.height)
                onLoupeChanged?(virtualCursor, fingerPt)
            }
        } else {
            directMaxFingerCount = max(directMaxFingerCount, count)
            cancelLongPressTimer()
            if loupeActive {
                loupeActive = false
                onLoupeChanged?(nil, nil)
            }
            if let btn = directDragButtonDown {
                directDragButtonDown = nil
                let norm = normalizedPoint(for: directStartPoint)
                onMouseButton?(Float(norm.x), Float(norm.y), btn, false)
            }
        }
    }

    private func handleDirectTouchesMoved(_ touches: [UITouch]) {
        guard !directTouchPositions.isEmpty else { return }

        if directTouchPositions.count >= 2 {
            // Two-finger pan -> smooth two-axis scroll in both Direct & Trackpad modes.
            var sumDx: CGFloat = 0
            var sumDy: CGFloat = 0
            var movedCount: CGFloat = 0
            for touch in touches {
                guard let prev = directTouchPositions[touch] else { continue }
                let cur = touch.location(in: self)
                directTouchPositions[touch] = cur
                sumDx += cur.x - prev.x
                sumDy += cur.y - prev.y
                movedCount += 1
            }
            if movedCount > 0 {
                let avgDx = sumDx / movedCount
                let avgDy = sumDy / movedCount
                directMovedDistance += hypot(avgDx, avgDy)
                let anchor: CGPoint
                if isTrackpadMode {
                    anchor = virtualCursor
                } else {
                    let avgX = directTouchPositions.values.reduce(0) { $0 + $1.x } / CGFloat(directTouchPositions.count)
                    let avgY = directTouchPositions.values.reduce(0) { $0 + $1.y } / CGFloat(directTouchPositions.count)
                    anchor = normalizedPoint(for: CGPoint(x: avgX, y: avgY))
                }
                onScroll?(Float(anchor.x), Float(anchor.y), Float(avgDx / 11.0), Float(avgDy / 11.0))
            }
            return
        }

        // Single-finger movement
        guard let touch = touches.first, let prev = directTouchPositions[touch] else { return }
        let cur = touch.location(in: self)
        directTouchPositions[touch] = cur
        let dx = cur.x - prev.x
        let dy = cur.y - prev.y
        directMovedDistance += hypot(dx, dy)

        if isTrackpadMode {
            let sensitivity: CGFloat = loupeActive ? 0.65 : 1.35
            let w = max(bounds.width, 1)
            let h = max(bounds.height, 1)
            let next = CGPoint(
                x: min(max(virtualCursor.x + (dx / w) * sensitivity, 0), 1),
                y: min(max(virtualCursor.y + (dy / h) * sensitivity, 0), 1)
            )
            virtualCursor = next
            onVirtualCursorChanged?(next)
            onPointerMove?(Float(next.x), Float(next.y))
            if loupeActive {
                onLoupeChanged?(next, CGPoint(x: next.x * w, y: next.y * h))
            }
            return
        }

        // Direct touch mode
        let norm = normalizedPoint(for: cur)
        if loupeActive {
            onPointerMove?(Float(norm.x), Float(norm.y))
            onLoupeChanged?(norm, cur)
            return
        }

        if hypot(cur.x - directStartPoint.x, cur.y - directStartPoint.y) > 10 {
            cancelLongPressTimer()
            if directDragButtonDown == nil {
                let startNorm = normalizedPoint(for: directStartPoint)
                let btn = effectivePrimaryTouchButton
                directDragButtonDown = btn
                onPointerMove?(Float(startNorm.x), Float(startNorm.y))
                onMouseButton?(Float(startNorm.x), Float(startNorm.y), btn, true)
            }
            onPointerMove?(Float(norm.x), Float(norm.y))
        }
    }

    private func handleDirectTouchesEnded(_ touches: [UITouch]) {
        var lastPoint = directStartPoint
        for touch in touches {
            lastPoint = touch.location(in: self)
            directTouchPositions.removeValue(forKey: touch)
        }
        guard directTouchPositions.isEmpty else { return }

        cancelLongPressTimer()
        let elapsed = CACurrentMediaTime() - directStartTime
        let wasLoupe = loupeActive
        if loupeActive {
            loupeActive = false
            onLoupeChanged?(nil, nil)
        }

        if isTrackpadMode {
            if directMaxFingerCount == 2 && directMovedDistance < 14 && elapsed < 0.35 {
                sendClick(at: virtualCursor, button: 1, count: 1)
            } else if directMaxFingerCount == 1 && directMovedDistance < 10 && elapsed < 0.32 {
                if dragLock {
                    onSetDragLock?(false)
                } else {
                    sendClick(at: virtualCursor, button: effectivePrimaryTouchButton, count: 1)
                }
            }
            return
        }

        // Direct touch mode
        let endNorm = normalizedPoint(for: lastPoint)
        if wasLoupe {
            sendClick(at: endNorm, button: effectivePrimaryTouchButton, count: 1)
            return
        }

        if let btn = directDragButtonDown {
            directDragButtonDown = nil
            onMouseButton?(Float(endNorm.x), Float(endNorm.y), btn, false)
            return
        }

        if directMaxFingerCount == 2 && directMovedDistance < 14 && elapsed < 0.35 {
            sendClick(at: endNorm, button: 1, count: 1)
            return
        }

        if directMaxFingerCount == 1 && directMovedDistance <= 12 {
            let now = CACurrentMediaTime()
            let isDoubleTap = (now - lastDirectTapTime) < 0.30
                && hypot(lastPoint.x - lastDirectTapPoint.x, lastPoint.y - lastDirectTapPoint.y) < 28
            lastDirectTapTime = isDoubleTap ? 0 : now
            lastDirectTapPoint = lastPoint
            sendClick(at: endNorm, button: effectivePrimaryTouchButton, count: isDoubleTap ? 2 : 1)
        }
    }

    private func cancelDirectTouchState() {
        cancelLongPressTimer()
        directTouchPositions.removeAll()
        if loupeActive {
            loupeActive = false
            onLoupeChanged?(nil, nil)
        }
        if let btn = directDragButtonDown {
            directDragButtonDown = nil
            let norm = normalizedPoint(for: directStartPoint)
            onMouseButton?(Float(norm.x), Float(norm.y), btn, false)
        }
    }

    private func scheduleLongPressLoupe(at startPoint: CGPoint) {
        cancelLongPressTimer()
        let item = DispatchWorkItem { [weak self] in
            guard let self,
                  self.isInteractive,
                  !self.isTrackpadMode,
                  self.directTouchPositions.count == 1,
                  self.directDragButtonDown == nil,
                  self.directMovedDistance <= 10 else { return }
            self.loupeActive = true
            let currentPt = self.directTouchPositions.values.first ?? startPoint
            let norm = self.normalizedPoint(for: currentPt)
            UIImpactFeedbackGenerator(style: .light).impactOccurred()
            self.onPointerMove?(Float(norm.x), Float(norm.y))
            self.onLoupeChanged?(norm, currentPt)
        }
        longPressWorkItem = item
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.35, execute: item)
    }

    private func cancelLongPressTimer() {
        longPressWorkItem?.cancel()
        longPressWorkItem = nil
    }

    private func sendClick(at normalized: CGPoint, button: UInt8, count: UInt8) {
        let nx = Float(normalized.x)
        let ny = Float(normalized.y)
        if isUspLive {
            onPointerMove?(nx, ny)
            let repeats = max(Int(count), 1)
            for _ in 0..<repeats {
                onMouseButton?(nx, ny, button, true)
                onMouseButton?(nx, ny, button, false)
            }
        } else {
            onFallbackTap?(nx, ny, button, count)
        }
    }

    // MARK: - iPadOS External Hardware Keyboard (`pressesBegan` / `Ended` / `Cancelled`)

    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        guard !isTyping else {
            super.pressesBegan(presses, with: event)
            return
        }
        var handled = false
        for press in presses {
            guard let key = press.key else { continue }

            // `Option + Space` opens or cycles the workspace switcher locally.
            if key.keyCode == .keyboardSpacebar
                && key.modifierFlags.contains(.alternate)
                && !key.modifierFlags.contains(.command)
                && !key.modifierFlags.contains(.control) {
                releaseAllHeldHardwareKeys()
                onOptionSpace?()
                handled = true
                continue
            }

            // `Esc × 2` within 400ms releases all input and exits the remote viewer.
            if key.keyCode == .keyboardEscape {
                let now = CACurrentMediaTime()
                if lastEscapeTimestamp > 0 && (now - lastEscapeTimestamp) <= 0.400 {
                    lastEscapeTimestamp = 0
                    releaseAllHeldHardwareKeys()
                    onDoubleEscape?()
                    handled = true
                    continue
                }
                lastEscapeTimestamp = now
            }

            guard isInteractive, let canonical = Self.canonicalKeyCode(for: key.keyCode) else { continue }
            heldHardwareKeys.insert(canonical)
            onKey?(canonical, true)
            handled = true
        }
        if !handled {
            super.pressesBegan(presses, with: event)
        }
    }

    override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        guard !isTyping else {
            super.pressesEnded(presses, with: event)
            return
        }
        var handled = false
        for press in presses {
            guard let key = press.key, let canonical = Self.canonicalKeyCode(for: key.keyCode) else { continue }
            if heldHardwareKeys.remove(canonical) != nil {
                onKey?(canonical, false)
                handled = true
            }
        }
        if !handled {
            super.pressesEnded(presses, with: event)
        }
    }

    override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        var handled = false
        for press in presses {
            guard let key = press.key, let canonical = Self.canonicalKeyCode(for: key.keyCode) else { continue }
            if heldHardwareKeys.remove(canonical) != nil {
                onKey?(canonical, false)
                handled = true
            }
        }
        if !handled {
            super.pressesCancelled(presses, with: event)
        }
    }

    private func releaseAllHeldHardwareKeys() {
        let keys = heldHardwareKeys
        heldHardwareKeys.removeAll()
        for code in keys {
            onKey?(code, false)
        }
    }

    /// Maps `UIKeyboardHIDUsage` directly to canonical `unbezel_proto::KeyCode` names.
    private static func canonicalKeyCode(for usage: UIKeyboardHIDUsage) -> String? {
        switch usage {
        case .keyboardA: return "KeyA"
        case .keyboardB: return "KeyB"
        case .keyboardC: return "KeyC"
        case .keyboardD: return "KeyD"
        case .keyboardE: return "KeyE"
        case .keyboardF: return "KeyF"
        case .keyboardG: return "KeyG"
        case .keyboardH: return "KeyH"
        case .keyboardI: return "KeyI"
        case .keyboardJ: return "KeyJ"
        case .keyboardK: return "KeyK"
        case .keyboardL: return "KeyL"
        case .keyboardM: return "KeyM"
        case .keyboardN: return "KeyN"
        case .keyboardO: return "KeyO"
        case .keyboardP: return "KeyP"
        case .keyboardQ: return "KeyQ"
        case .keyboardR: return "KeyR"
        case .keyboardS: return "KeyS"
        case .keyboardT: return "KeyT"
        case .keyboardU: return "KeyU"
        case .keyboardV: return "KeyV"
        case .keyboardW: return "KeyW"
        case .keyboardX: return "KeyX"
        case .keyboardY: return "KeyY"
        case .keyboardZ: return "KeyZ"

        case .keyboard0, .keypad0: return "Digit0"
        case .keyboard1, .keypad1: return "Digit1"
        case .keyboard2, .keypad2: return "Digit2"
        case .keyboard3, .keypad3: return "Digit3"
        case .keyboard4, .keypad4: return "Digit4"
        case .keyboard5, .keypad5: return "Digit5"
        case .keyboard6, .keypad6: return "Digit6"
        case .keyboard7, .keypad7: return "Digit7"
        case .keyboard8, .keypad8: return "Digit8"
        case .keyboard9, .keypad9: return "Digit9"

        case .keyboardReturnOrEnter, .keypadEnter: return "Enter"
        case .keyboardEscape: return "Escape"
        case .keyboardDeleteOrBackspace: return "Backspace"
        case .keyboardTab: return "Tab"
        case .keyboardSpacebar: return "Space"
        case .keyboardHyphen, .keypadHyphen: return "Minus"
        case .keyboardEqualSign, .keypadEqualSign: return "Equal"
        case .keyboardOpenBracket: return "BracketLeft"
        case .keyboardCloseBracket: return "BracketRight"
        case .keyboardBackslash: return "Backslash"
        case .keyboardSemicolon: return "Semicolon"
        case .keyboardQuote: return "Quote"
        case .keyboardGraveAccentAndTilde: return "Grave"
        case .keyboardComma, .keypadComma: return "Comma"
        case .keyboardPeriod, .keypadPeriod: return "Period"
        case .keyboardSlash, .keypadSlash: return "Slash"
        case .keyboardDeleteForward: return "Delete"
        case .keyboardInsert: return "Insert"
        case .keyboardHome: return "Home"
        case .keyboardEnd: return "End"
        case .keyboardPageUp: return "PageUp"
        case .keyboardPageDown: return "PageDown"
        case .keyboardUpArrow: return "ArrowUp"
        case .keyboardDownArrow: return "ArrowDown"
        case .keyboardLeftArrow: return "ArrowLeft"
        case .keyboardRightArrow: return "ArrowRight"
        case .keyboardCapsLock: return "CapsLock"
        case .keyboardScrollLock: return "ScrollLock"

        case .keyboardLeftControl: return "ControlLeft"
        case .keyboardRightControl: return "ControlRight"
        case .keyboardLeftShift: return "ShiftLeft"
        case .keyboardRightShift: return "ShiftRight"
        case .keyboardLeftAlt: return "AltLeft"
        case .keyboardRightAlt: return "AltRight"
        case .keyboardLeftGUI: return "MetaLeft"
        case .keyboardRightGUI: return "MetaRight"

        case .keyboardF1: return "F1"
        case .keyboardF2: return "F2"
        case .keyboardF3: return "F3"
        case .keyboardF4: return "F4"
        case .keyboardF5: return "F5"
        case .keyboardF6: return "F6"
        case .keyboardF7: return "F7"
        case .keyboardF8: return "F8"
        case .keyboardF9: return "F9"
        case .keyboardF10: return "F10"
        case .keyboardF11: return "F11"
        case .keyboardF12: return "F12"

        default:
            return nil
        }
    }
}
