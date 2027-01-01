import CoreGraphics
import PhotosUI
import SwiftUI
import UIKit
import UniformTypeIdentifiers

/// 100% Full-Screen `#0F131C` Unified Workspace Remote Viewer for iPhone and iPadOS.
///
/// Hard UX guarantees:
/// - Never splits top/bottom screen in portrait or landscape: full-screen dark charcoal `#0F131C`
///   zero-copy `CAMetalLayer` stage (`ignoresSafeArea`) at all times.
/// - UU-style full-screen virtual mouse emulation (`Pointer` / `trackpad` default, 1-tap toggle to
///   `DirectTouch` / `direct`), driven by `RemoteGestureController` aligned with `MobileGesture.tla`.
/// - 2.5s auto-hiding floating HUD + draggable edge-snapping UU floating ball + top `48×4` handle.
/// - Synchronous GPU surface detach (`NoGpuSubmitAfterDetach`), 120Hz `CADisplayLink` VSync,
///   `isIdleTimerDisabled`, `AVAudioSession` headphone auto-unmute, and zero-disconnect Personal
///   Space collaboration (direct photo/file inbox delivery, clipboard push+paste, Coffee Table drawer).
struct RemoteView: View {
    @EnvironmentObject private var store: UnbezelStore
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.displayScale) private var displayScale

    // Core non-SwiftUI controllers held stably across re-renders
    @State private var gestureController = RemoteGestureController()
    @State private var displayLinkDriver = ProMotionDisplayLinkDriver()
    @State private var audioController = RemoteAudioSessionController()

    // Full-screen HUD & overlay state
    @State private var hudVisible = true
    @State private var hudAutoHideTask: Task<Void, Never>?
    @State private var showQualitySheet = false
    @State private var showDisplayPopover = false
    @State private var showCollabBar = false
    @State private var showCoffeeTableDrawer = false
    @State private var showShortcutBar = false
    @State private var typing = false
    @State private var lockScreenBarDismissed = false
    @State private var rightClickMode = false
    @State private var loupeAssistToggle = false
    @State private var dragLocked = false
    @State private var stickyModifiers: Set<String> = []
    @State private var hardwarePointerActive = false
    @State private var isAppForeground = true

    // Viewport zoom/pan + keyboard auto-focus zoom restoration
    @State private var viewportTransform = ViewportTransformState()
    @State private var preKeyboardViewport: ViewportTransformState?
    @State private var keyboardHeightPt: CGFloat = 0
    @State private var drawableSize: CGSize = UIScreen.main.bounds.size

    // Lightweight 1-second HUD toast (monitor switch, zoom feedback, etc.)
    @State private var stageToast: String?
    @State private var stageToastTask: Task<Void, Never>?
    @State private var dismissedInputFeedback: String?

    // In-stream zero-disconnect file & photo pickers (recipient locked on button press)
    @State private var pickingCollabPhotos = false
    @State private var collabPhotoItems: [PhotosPickerItem] = []
    @State private var pickingCollabFiles = false
    @State private var lockedCollabFileTarget: String?

    @State private var autoFallbackRequestedKey: String = ""

    private var remote: RemoteUiSnapshot { store.snapshot.remote }
    private var stream: RemoteStreamUiSnapshot { remote.stream }
    private var switcherItems: [WorkspaceSwitcherItemUi] { store.snapshot.workspaceSwitcher }
    private var canInteract: Bool { store.canInteractWithRemote }
    private var gestureMode: RemoteGestureMode {
        stream.pointerMode == "direct" ? .directTouch : .pointer
    }
    private var isPointerMode: Bool { gestureMode == .pointer }
    private var showLockScreenBar: Bool {
        remote.screenLocked && !remote.viewOnly && !lockScreenBarDismissed
    }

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

    private var sourceFrameSize: CGSize {
        if stream.width > 0 && stream.height > 0 {
            return CGSize(width: CGFloat(stream.width), height: CGFloat(stream.height))
        }
        if remote.logicalWidth > 1 && remote.logicalHeight > 1 {
            return CGSize(width: CGFloat(remote.logicalWidth), height: CGFloat(remote.logicalHeight))
        }
        if let img = store.remoteScreenshot {
            return img.size
        }
        return CGSize(width: 1920, height: 1080)
    }

    private var isShowingFallbackPng: Bool {
        !stream.active && store.remoteScreenshot != nil
    }

    private var statusText: String {
        if let holder = remote.controlHolderLabel, !holder.isEmpty {
            return "控制权由 \(holder) 持有"
        }
        if !remote.controlStatusLabel.isEmpty {
            return remote.controlStatusLabel
        }
        if !remote.canPreview { return "设备已断开" }
        if stream.waking { return "正在唤醒远端屏幕…" }
        if stream.connecting { return "正在接通工作区…" }
        if remote.isLoading { return "正在读取画面…" }
        if canInteract { return "可控制" }
        return remote.hasFrame || store.remoteScreenshot != nil ? "仅查看" : "等待首帧…"
    }

    private var telemetryPillText: String {
        if stream.active {
            let fpsText = "\(Int(round(stream.fps)))fps"
            let rttText = "\(Int(round(stream.rttMs)))ms"
            if !stream.transport.isEmpty {
                return "\(fpsText) · \(rttText) · \(stream.transport)"
            }
            return "\(fpsText) · \(rttText)"
        }
        return store.remoteScreenshot != nil ? "单帧" : "画质"
    }

    private var shouldPauseHudAutoHide: Bool {
        showQualitySheet
            || showDisplayPopover
            || showCollabBar
            || showCoffeeTableDrawer
            || showShortcutBar
            || typing
            || showLockScreenBar
            || stream.connecting
            || stream.waking
    }

    var body: some View {
        GeometryReader { geo in
            let safeInsets = geo.safeAreaInsets
            ZStack {
                // Layer 0: Full-screen #0F131C charcoal backdrop (100% edge-to-edge, never split)
                StagePalette.background
                    .ignoresSafeArea()

                // Layer 1: Single-frame PNG fallback ONLY when USP live stream is inactive
                if isShowingFallbackPng, let fallbackImg = store.remoteScreenshot {
                    fallbackImageLayer(image: fallbackImg, containerSize: geo.size)
                        .ignoresSafeArea()
                        .allowsHitTesting(false)
                }

                // Layer 2: Zero-copy CAMetalLayer host + unified UU gesture & iPad hardware input
                MetalRemoteSurfaceView(
                    isAppForeground: isAppForeground,
                    isMetalPresentationVisible: !isShowingFallbackPng,
                    isInteractive: canInteract,
                    isViewOnly: remote.viewOnly,
                    gestureMode: gestureMode,
                    isUspLive: stream.active || store.remoteScreenshotIsUspLive,
                    hasRouteToken: remote.routeToken != 0,
                    rightClickMode: rightClickMode,
                    loupeAssistToggle: loupeAssistToggle,
                    isTyping: typing || showLockScreenBar,
                    sourceSize: sourceFrameSize,
                    viewportTransform: viewportTransform,
                    gestureController: gestureController,
                    onSurfaceAttachedChanged: { attached in
                        store.setMetalSurfaceAttached(attached)
                        if attached {
                            store.setViewportTransform(viewportTransform)
                        }
                    },
                    onDrawableSizeChanged: { size in
                        if size.width > 1 && size.height > 1 {
                            drawableSize = size
                        }
                    },
                    onHardwarePointerStateChanged: { active in
                        if hardwarePointerActive != active {
                            hardwarePointerActive = active
                        }
                    },
                    onHardwarePointerMove: { nx, ny in
                        store.sendPointerMove(normalizedX: nx, normalizedY: ny)
                    },
                    onHardwareMouseButton: { nx, ny, btn, down in
                        store.sendMouseButton(normalizedX: nx, normalizedY: ny, button: btn, down: down)
                    },
                    onHardwareScroll: { nx, ny, dx, dy in
                        store.sendHotPathScroll(normalizedX: nx, normalizedY: ny, dx: dx, dy: dy)
                    },
                    onHardwareKey: { code, down in
                        store.sendRemoteKey(code: code, down: down)
                    },
                    onOptionSpace: {
                        handleOptionSpace()
                    },
                    onDoubleEscape: {
                        exitViewer()
                    }
                )
                .ignoresSafeArea()

                // Layer 3: Empty placeholder or connecting/waking transition
                if !stream.active && !remote.hasFrame && store.remoteScreenshot == nil && !stream.connecting && !stream.waking {
                    emptyStagePlaceholder
                }

                if stream.connecting || stream.waking {
                    transitionOverlay
                }

                // Layer 4: Top minimal 48x4 grabber handle (when HUD hidden) OR expanded floating top HUD
                VStack(spacing: 0) {
                    if hudVisible {
                        floatingTopHud(safeTop: safeInsets.top)
                            .transition(.move(edge: .top).combined(with: .opacity))
                    } else {
                        topMinimalGrabberHandle(safeTop: safeInsets.top)
                            .transition(.opacity)
                    }

                    // Control eviction / Windows UIPI input feedback warning banners
                    topStatusBanners

                    Spacer(minLength: 0)

                    // Lightweight 1s Toast (3-finger monitor switch / zoom level)
                    if let toast = stageToast {
                        Text(toast)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.white)
                            .padding(.horizontal, 14)
                            .padding(.vertical, 8)
                            .background(Color(hex: 0x151B28).opacity(0.92), in: Capsule())
                            .overlay { Capsule().strokeBorder(StagePalette.border) }
                            .shadow(color: Color.black.opacity(0.4), radius: 8, y: 2)
                            .padding(.bottom, 12)
                            .transition(.opacity.combined(with: .scale(scale: 0.94)))
                    }

                    // Bottom floating overlays (Personal Space Collab, Shortcut bar, Keyboard, Lock Screen, Quick HUD)
                    VStack(spacing: 6) {
                        if showCollabBar {
                            PersonalSpaceCollabCapsule(
                                targetLabel: remote.viewTargetLabel,
                                canInteract: canInteract,
                                canPullClipboard: store.snapshot.clipboard.canPullText,
                                tableUnread: store.snapshot.table.unreadTotal,
                                onPickPhotos: { startInStreamPhotoPicker() },
                                onPickFiles: { startInStreamFilePicker() },
                                onPushClipboardAndPaste: { pushClipboardAndPaste() },
                                onPullClipboard: {
                                    store.pullRemoteClipboard()
                                    showStageToast("已拉取桌面剪贴板")
                                },
                                onOpenCoffeeTable: {
                                    showCollabBar = false
                                    showCoffeeTableDrawer = true
                                },
                                onClose: {
                                    withAnimation(.easeOut(duration: 0.18)) { showCollabBar = false }
                                    scheduleHudAutoHide()
                                }
                            )
                            .padding(.horizontal, 12)
                            .transition(.move(edge: .bottom).combined(with: .opacity))
                        }

                        if showShortcutBar && !remote.viewOnly {
                            RemoteShortcutBarView(
                                isTargetMac: isTargetMac,
                                canInteract: canInteract,
                                stickyModifiers: stickyModifiers,
                                onToggleStickyModifier: { toggleStickyModifier($0) },
                                onSendKey: { sendSingleShortcutKey($0) },
                                onSendChord: { mods, key in
                                    releaseStickyModifiersOnly()
                                    store.sendRemoteHotkey(modifiers: mods, key: key)
                                },
                                onEmergencyReleaseAll: {
                                    handleInterrupt(.keyboardToggle, notifyToast: "已释放全部按键与鼠标键")
                                }
                            )
                            .transition(.move(edge: .bottom).combined(with: .opacity))
                        }

                        if showLockScreenBar {
                            SecureLockScreenBar(
                                isTargetMac: isTargetMac,
                                canInteract: canInteract,
                                inputFeedback: remote.inputFeedback,
                                onSendKey: { code in
                                    store.sendRemoteKey(code: code, down: true)
                                    store.sendRemoteKey(code: code, down: false)
                                },
                                onSendChord: { mods, key in
                                    store.sendRemoteHotkey(modifiers: mods, key: key)
                                },
                                onDismiss: {
                                    lockScreenBarDismissed = true
                                    restoreViewportAfterKeyboard()
                                }
                            )
                            .transition(.move(edge: .bottom).combined(with: .opacity))
                        } else if typing && !remote.viewOnly {
                            RemoteSoftKeyboardBar(
                                text: $store.remoteTypeInput,
                                canInteract: canInteract,
                                onCommitText: { committed in
                                    commitSoftKeyboardText(committed)
                                },
                                onEmptyBackspace: {
                                    store.sendRemoteKey(code: "Backspace", down: true)
                                    store.sendRemoteKey(code: "Backspace", down: false)
                                },
                                onEmptyEnter: {
                                    store.sendRemoteKey(code: "Enter", down: true)
                                    store.sendRemoteKey(code: "Enter", down: false)
                                },
                                onDismiss: {
                                    withAnimation(.easeOut(duration: 0.18)) { typing = false }
                                }
                            )
                            .transition(.move(edge: .bottom).combined(with: .opacity))
                        } else if hudVisible {
                            floatingBottomHud(safeBottom: safeInsets.bottom)
                                .transition(.move(edge: .bottom).combined(with: .opacity))
                        }
                    }
                    .padding(.bottom, keyboardHeightPt > 0 ? max(keyboardHeightPt - safeInsets.bottom, 0) : 0)
                }

                // Layer 5: UU-style draggable edge-snapping floating control ball (always reachable!)
                FloatingControlBallView(
                    containerSize: geo.size,
                    safeAreaInsets: safeInsets,
                    hudVisible: hudVisible,
                    isPointerMode: isPointerMode,
                    isViewOnly: remote.viewOnly,
                    dragLocked: dragLocked,
                    privacyCurtainActive: remote.privacyCurtainActive,
                    onTap: {
                        withAnimation(.easeOut(duration: 0.2)) {
                            hudVisible.toggle()
                        }
                        if hudVisible {
                            scheduleHudAutoHide()
                        } else {
                            hudAutoHideTask?.cancel()
                        }
                    }
                )
            }
            .ignoresSafeArea()
        }
        .statusBarHidden(!hudVisible)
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
        .animation(.easeOut(duration: 0.2), value: hudVisible)
        .animation(.easeOut(duration: 0.18), value: stageToast)
        .sheet(isPresented: $showQualitySheet) {
            RemoteSecurityAndQualitySheet(
                remote: remote,
                viewportSize: drawableSize,
                displayScale: displayScale,
                autoUnmuteOnHeadphones: store.autoUnmuteOnHeadphones,
                onTogglePrivacyMask: { enabled in
                    store.setRemotePrivacyCurtain(
                        maskDisplay: enabled,
                        lockOnDisconnect: remote.privacyLockOnDisconnect
                    )
                },
                onToggleLockOnDisconnect: { enabled in
                    store.setRemotePrivacyCurtain(
                        maskDisplay: remote.privacyMaskDisplay,
                        lockOnDisconnect: enabled
                    )
                },
                onToggleAdaptive: { enabled in
                    let target = SafeAdaptiveDisplaySizer.computeTarget(
                        viewportSize: drawableSize,
                        displayScale: displayScale
                    )
                    store.setAdaptiveDisplay(
                        enabled: enabled,
                        width: target.width,
                        height: target.height,
                        scaleFactor: target.scaleFactor,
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
                onToggleAudioMuted: { muted in
                    store.setRemoteAudioMuted(muted)
                },
                onToggleAutoUnmuteOnHeadphones: { enabled in
                    store.autoUnmuteOnHeadphones = enabled
                    audioController.updateAutoUnmutePreference(enabled)
                },
                onRefreshPng: {
                    store.refreshRemoteScreenshot()
                    showQualitySheet = false
                },
                onWake: {
                    let target = remote.viewTarget ?? remote.viewTargetFingerprint
                    store.wakeRemoteDisplay(target: target, openStream: true)
                    showQualitySheet = false
                },
                onReleaseAllInput: {
                    handleInterrupt(.keyboardToggle, notifyToast: "已释放全部按键与鼠标键")
                    showQualitySheet = false
                }
            )
            .presentationDetents([.medium, .large])
        }
        .sheet(isPresented: $showCoffeeTableDrawer) {
            NavigationStack {
                CoffeeTableView()
                    .environmentObject(store)
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) {
                            Button("返回画面") { showCoffeeTableDrawer = false }
                        }
                    }
            }
            .preferredColorScheme(.light)
            .tint(unbezelCobalt)
            .presentationDetents([.medium, .large])
        }
        .photosPicker(
            isPresented: $pickingCollabPhotos,
            selection: $collabPhotoItems,
            maxSelectionCount: 20,
            selectionBehavior: .ordered,
            matching: .any(of: [.images, .videos])
        )
        .onChange(of: collabPhotoItems) { items in
            guard !items.isEmpty else { return }
            collabPhotoItems = []
            guard let target = lockedCollabFileTarget, store.snapshot.files.fileTarget == target else {
                store.showNotice(level: "warn", message: "接收设备已变更，照片未发送")
                return
            }
            store.sendPickedPhotosToTarget(items, expectedTarget: target)
        }
        .fileImporter(
            isPresented: $pickingCollabFiles,
            allowedContentTypes: [.item],
            allowsMultipleSelection: true
        ) { result in
            handlePickedCollabFiles(result)
        }
        .onAppear {
            configureGestureCallbacks()
            enterForegroundSession()
            scheduleHudAutoHide()
        }
        .onDisappear {
            leaveSessionCompletely()
        }
        .onReceive(NotificationCenter.default.publisher(for: UIApplication.willResignActiveNotification)) { _ in
            handleBackgroundOrResignActive(enteringBackground: false)
        }
        .onReceive(NotificationCenter.default.publisher(for: UIApplication.didBecomeActiveNotification)) { _ in
            resumeFromForeground()
        }
        .onReceive(NotificationCenter.default.publisher(for: UIResponder.keyboardWillShowNotification)) { note in
            if let frame = note.userInfo?[UIResponder.keyboardFrameEndUserInfoKey] as? CGRect {
                withAnimation(.easeOut(duration: 0.22)) {
                    keyboardHeightPt = frame.height
                }
                applyKeyboardAutoFocusZoom(keyboardHeight: frame.height)
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: UIResponder.keyboardWillHideNotification)) { _ in
            withAnimation(.easeOut(duration: 0.2)) {
                keyboardHeightPt = 0
            }
            restoreViewportAfterKeyboard()
        }
        .onChange(of: scenePhase) { phase in
            switch phase {
            case .background:
                handleBackgroundOrResignActive(enteringBackground: true)
            case .inactive:
                handleBackgroundOrResignActive(enteringBackground: false)
            case .active:
                resumeFromForeground()
            @unknown default:
                break
            }
        }
        .onChange(of: remote.viewTarget) { _ in
            typing = false
            lockScreenBarDismissed = false
            dismissedInputFeedback = nil
            resetViewportTransform()
            handleInterrupt(.targetSwitch)
            syncControlAndRelativeLock()
            triggerPngFallbackIfNeeded()
        }
        .onChange(of: remote.routeToken) { _ in
            syncControlAndRelativeLock()
        }
        .onChange(of: canInteract) { interactive in
            if !interactive {
                typing = false
                handleInterrupt(.viewOnly)
            }
            syncControlAndRelativeLock()
        }
        .onChange(of: remote.viewOnly) { viewOnly in
            if viewOnly {
                typing = false
                handleInterrupt(.viewOnly)
            }
            syncControlAndRelativeLock()
        }
        .onChange(of: stream.pointerMode) { _ in
            handleInterrupt(.switchMode)
            syncControlAndRelativeLock()
        }
        .onChange(of: remote.controlHolderLabel) { holder in
            if let holder, !holder.isEmpty {
                handleInterrupt(.controlEvicted, notifyToast: "控制权正由 \(holder) 持有")
            }
        }
        .onChange(of: remote.screenLocked) { locked in
            if locked {
                lockScreenBarDismissed = false
                typing = false
                handleInterrupt(.keyboardToggle)
            } else {
                restoreViewportAfterKeyboard()
            }
        }
        .onChange(of: typing) { isTyping in
            if isTyping {
                handleInterrupt(.keyboardToggle)
                applyKeyboardAutoFocusZoom(keyboardHeight: max(keyboardHeightPt, drawableSize.height * 0.38))
            } else {
                restoreViewportAfterKeyboard()
                scheduleHudAutoHide()
            }
            syncControlAndRelativeLock()
        }
        .onChange(of: stream.connecting) { _ in triggerPngFallbackIfNeeded() }
        .onChange(of: stream.waking) { _ in triggerPngFallbackIfNeeded() }
        .onChange(of: stream.active) { _ in
            syncControlAndRelativeLock()
            triggerPngFallbackIfNeeded()
        }
    }

    // MARK: - Top Minimal Grabber Handle (48x4) & Floating Top HUD

    private func topMinimalGrabberHandle(safeTop: CGFloat) -> some View {
        Button {
            withAnimation(.easeOut(duration: 0.2)) { hudVisible = true }
            scheduleHudAutoHide()
        } label: {
            Capsule()
                .fill(Color.white.opacity(0.45))
                .frame(width: 48, height: 4)
                .padding(.horizontal, 24)
                .padding(.vertical, 12)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .padding(.top, max(safeTop - 4, 4))
        .gesture(
            DragGesture(minimumDistance: 12)
                .onEnded { value in
                    if value.translation.height > 14 {
                        withAnimation(.easeOut(duration: 0.2)) { hudVisible = true }
                        scheduleHudAutoHide()
                    }
                }
        )
        .accessibilityLabel("展开远控顶部控制条")
    }

    private func floatingTopHud(safeTop: CGFloat) -> some View {
        VStack(spacing: 6) {
            // Compact Workspace Switcher Strip
            if !switcherItems.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 6) {
                        ForEach(switcherItems) { item in
                            Button {
                                switchToWorkspaceItem(item)
                                scheduleHudAutoHide()
                            } label: {
                                HStack(spacing: 5) {
                                    Image(systemName: iconForPlatformKind(item.platformKind))
                                        .font(.caption2.weight(.semibold))
                                    Text(item.displayName)
                                        .font(.caption.weight(.semibold))
                                        .lineLimit(1)
                                    if item.screenOff {
                                        Image(systemName: "moon.fill")
                                            .font(.system(size: 8))
                                            .foregroundStyle(item.active ? .white.opacity(0.9) : StagePalette.muted)
                                    } else if !item.online && item.wanReachable {
                                        Circle()
                                            .fill(item.active ? .white.opacity(0.9) : StagePalette.muted)
                                            .frame(width: 5, height: 5)
                                    }
                                }
                                .foregroundStyle(item.active ? .white : .white.opacity(0.86))
                                .padding(.horizontal, 11)
                                .frame(minHeight: 32)
                                .background(
                                    item.active ? unbezelCobalt : Color(hex: 0x1A2130).opacity(0.92),
                                    in: Capsule()
                                )
                                .overlay {
                                    if !item.active {
                                        Capsule().strokeBorder(StagePalette.border, lineWidth: 1)
                                    }
                                }
                            }
                            .buttonStyle(.plain)
                        }
                    }
                    .padding(.horizontal, 12)
                }
            }

            // Main frosted floating header capsule
            HStack(spacing: 6) {
                Button {
                    exitViewer()
                } label: {
                    Image(systemName: "chevron.left")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(.white)
                        .frame(width: 36, height: 36)
                        .background(StagePalette.control, in: Circle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("退出远控")

                VStack(alignment: .leading, spacing: 1) {
                    HStack(spacing: 5) {
                        Text(remote.canPreview ? remote.viewTargetLabel : "工作空间画面")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.white)
                            .lineLimit(1)
                        if remote.privacyCurtainActive {
                            Image(systemName: "lock.shield.fill")
                                .font(.caption2)
                                .foregroundStyle(StagePalette.ok)
                        }
                        if remote.screenLocked {
                            Image(systemName: "lock.fill")
                                .font(.caption2)
                                .foregroundStyle(StagePalette.warn)
                        }
                    }
                    Text(statusText)
                        .font(.system(size: 10, weight: .medium))
                        .foregroundStyle(canInteract ? StagePalette.ok : StagePalette.muted)
                        .lineLimit(1)
                }

                Spacer(minLength: 4)

                // Multi-display 2D mini-map capsule (`屏 1/2`)
                if remote.monitorCount > 1 || remote.displays.count > 1 {
                    let totalDisplays = max(remote.displays.count, remote.monitorCount)
                    Button {
                        showDisplayPopover = true
                    } label: {
                        HStack(spacing: 4) {
                            Image(systemName: "display.2")
                                .font(.caption2)
                            Text("屏 \(stream.displayIndex + 1)/\(totalDisplays)")
                                .font(.caption2.weight(.semibold))
                        }
                        .foregroundStyle(.white)
                        .padding(.horizontal, 9)
                        .frame(height: 32)
                        .background(StagePalette.control, in: Capsule())
                        .overlay { Capsule().strokeBorder(StagePalette.border) }
                    }
                    .buttonStyle(.plain)
                    .popover(isPresented: $showDisplayPopover, arrowEdge: .top) {
                        VStack(alignment: .leading, spacing: 10) {
                            Text("选择远端显示器")
                                .font(.headline)
                                .foregroundStyle(UnbezelPalette.ink)
                            MultiDisplayMiniMapView(
                                displays: remote.displays,
                                monitorCount: remote.monitorCount,
                                activeDisplayIndex: stream.displayIndex,
                                onSelectDisplay: { idx in
                                    selectDisplay(idx)
                                    showDisplayPopover = false
                                }
                            )
                        }
                        .padding(14)
                        .frame(width: 300)
                        .preferredColorScheme(.light)
                    }
                }

                if remote.targetScreenOff {
                    Button {
                        let target = remote.viewTarget ?? remote.viewTargetFingerprint
                        store.wakeRemoteDisplay(target: target, openStream: true)
                    } label: {
                        HStack(spacing: 4) {
                            Image(systemName: "sun.max.fill").font(.caption2)
                            Text("唤醒").font(.caption2.weight(.semibold))
                        }
                        .foregroundStyle(.white)
                        .padding(.horizontal, 9)
                        .frame(height: 32)
                        .background(unbezelCobalt, in: Capsule())
                    }
                    .buttonStyle(.plain)
                }

                // Telemetry & Security/Quality Sheet trigger
                Button {
                    showQualitySheet = true
                } label: {
                    HStack(spacing: 4) {
                        Image(systemName: remote.privacyCurtainActive ? "lock.shield.fill" : "slider.horizontal.3")
                            .font(.caption2)
                            .foregroundStyle(remote.privacyCurtainActive ? StagePalette.ok : .white)
                        Text(telemetryPillText)
                            .font(.system(size: 11, weight: .semibold, design: .monospaced))
                            .lineLimit(1)
                    }
                    .foregroundStyle(.white)
                    .padding(.horizontal, 10)
                    .frame(height: 32)
                    .background(StagePalette.control, in: Capsule())
                    .overlay { Capsule().strokeBorder(StagePalette.border) }
                }
                .buttonStyle(.plain)
                .accessibilityLabel("安全与画质设置")
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .background(Color(hex: 0x131926).opacity(0.88), in: RoundedRectangle(cornerRadius: 16))
            .overlay { RoundedRectangle(cornerRadius: 16).strokeBorder(StagePalette.border.opacity(0.9)) }
            .padding(.horizontal, 10)
        }
        .padding(.top, max(safeTop + 4, 10))
    }

    // MARK: - Top Status Banners (InputFeedback / Control Holder)

    @ViewBuilder
    private var topStatusBanners: some View {
        VStack(spacing: 6) {
            if let feedback = remote.inputFeedback,
               !feedback.isEmpty,
               feedback != dismissedInputFeedback,
               !showLockScreenBar {
                HStack(spacing: 8) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.caption)
                        .foregroundStyle(StagePalette.warn)
                    Text(feedback)
                        .font(.caption2.weight(.medium))
                        .foregroundStyle(.white)
                        .lineLimit(2)
                    Spacer(minLength: 4)
                    Button {
                        dismissedInputFeedback = feedback
                    } label: {
                        Image(systemName: "xmark")
                            .font(.caption2.weight(.bold))
                            .foregroundStyle(StagePalette.muted)
                            .frame(width: 24, height: 24)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 7)
                .background(Color(hex: 0x261E12).opacity(0.92), in: RoundedRectangle(cornerRadius: 12))
                .overlay { RoundedRectangle(cornerRadius: 12).strokeBorder(StagePalette.warn.opacity(0.5)) }
                .padding(.horizontal, 14)
                .padding(.top, 6)
            }
        }
    }

    // MARK: - Bottom Floating Quick Action Bar

    private func floatingBottomHud(safeBottom: CGFloat) -> some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 7) {
                // Pointer Mode vs DirectTouch Mode toggle
                hudPill(
                    isPointerMode ? "指针模式" : "触控模式",
                    icon: isPointerMode ? "cursorarrow.motionlines" : "hand.tap",
                    active: isPointerMode,
                    enabled: true
                ) {
                    let next = isPointerMode ? "direct" : "trackpad"
                    store.setPointerMode(next)
                    showStageToast(next == "trackpad" ? "已切换为指针模式（全屏模拟鼠标）" : "已切换为触控模式（直接点击）")
                    scheduleHudAutoHide()
                }

                // Real-time Control <-> View-Only toggle
                hudPill(
                    remote.viewOnly ? "仅查看" : "可控制",
                    icon: remote.viewOnly ? "eye.fill" : "hand.point.up.left.fill",
                    active: remote.userViewOnly,
                    enabled: remote.viewTarget != nil
                ) {
                    let nextViewOnly = !remote.userViewOnly
                    store.setRemoteViewOnly(nextViewOnly)
                    showStageToast(nextViewOnly ? "已切换为仅查看" : "已恢复远端操控")
                    scheduleHudAutoHide()
                }

                // Audio Mute / Unmute
                hudPill(
                    stream.audioMuted ? "静音" : "声音",
                    icon: (!stream.audioSupported || stream.audioMuted) ? "speaker.slash.fill" : "speaker.wave.2.fill",
                    active: stream.audioSupported && !stream.audioMuted,
                    enabled: stream.audioSupported
                ) {
                    store.setRemoteAudioMuted(!stream.audioMuted)
                    scheduleHudAutoHide()
                }

                // Personal Space Collaboration Capsule
                hudPill(
                    "协同",
                    icon: "sparkles.rectangle.stack",
                    active: showCollabBar,
                    enabled: remote.viewTarget != nil
                ) {
                    withAnimation(.easeOut(duration: 0.18)) {
                        showCollabBar.toggle()
                    }
                    scheduleHudAutoHide()
                }

                if !remote.viewOnly {
                    if isPointerMode {
                        hudPill(
                            "拖拽锁",
                            icon: dragLocked ? "lock.fill" : "lock.open",
                            active: dragLocked,
                            enabled: canInteract || dragLocked
                        ) {
                            gestureController.setDragLocked(!dragLocked)
                            scheduleHudAutoHide()
                        }
                    } else {
                        hudPill(
                            "放大镜",
                            icon: "magnifyingglass.circle",
                            active: loupeAssistToggle,
                            enabled: canInteract || loupeAssistToggle
                        ) {
                            loupeAssistToggle.toggle()
                            scheduleHudAutoHide()
                        }
                    }

                    hudPill(
                        "快捷键",
                        icon: "command",
                        active: showShortcutBar,
                        enabled: canInteract || showShortcutBar
                    ) {
                        withAnimation(.easeOut(duration: 0.18)) {
                            showShortcutBar.toggle()
                        }
                        scheduleHudAutoHide()
                    }

                    hudPill(
                        "键盘",
                        icon: "keyboard",
                        active: typing || showLockScreenBar,
                        enabled: canInteract || typing
                    ) {
                        if remote.screenLocked {
                            withAnimation(.easeOut(duration: 0.18)) {
                                lockScreenBarDismissed.toggle()
                            }
                        } else {
                            withAnimation(.easeOut(duration: 0.18)) {
                                typing.toggle()
                            }
                        }
                    }
                }

                if viewportTransform.isZoomed {
                    hudPill(
                        String(format: "%.1f× 复位", viewportTransform.zoom),
                        icon: "arrow.down.right.and.arrow.up.left",
                        active: true,
                        enabled: true
                    ) {
                        resetViewportTransform()
                        showStageToast("画面已复位 1.0×")
                        scheduleHudAutoHide()
                    }
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
        }
        .background(Color(hex: 0x131926).opacity(0.90), in: Capsule())
        .overlay { Capsule().strokeBorder(StagePalette.border.opacity(0.9)) }
        .padding(.horizontal, 10)
        .padding(.bottom, max(safeBottom + 6, 12))
    }

    private func hudPill(
        _ title: String,
        icon: String,
        active: Bool,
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
            .padding(.horizontal, 11)
            .frame(height: 36)
            .background(active ? unbezelCobalt : StagePalette.control, in: Capsule())
            .overlay {
                Capsule().strokeBorder(active ? unbezelCobalt : StagePalette.border)
            }
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .disabled(!enabled)
        .opacity(enabled ? 1 : 0.45)
        .accessibilityAddTraits(active ? .isSelected : [])
    }

    // MARK: - Single-Frame Fallback Layer (Used Only When USP Live Stream Is Inactive)

    private func fallbackImageLayer(image: UIImage, containerSize: CGSize) -> some View {
        let proj = viewportTransform.computeProjection(
            srcWidth: image.size.width,
            srcHeight: image.size.height,
            dstWidth: max(containerSize.width, 1),
            dstHeight: max(containerSize.height, 1)
        )
        let drawnW = containerSize.width / CGFloat(max(proj.uScale, 0.001))
        let drawnH = containerSize.height / CGFloat(max(proj.vScale, 0.001))
        let originX = -CGFloat(proj.uOffset) * drawnW
        let originY = -CGFloat(proj.vOffset) * drawnH

        return ZStack(alignment: .topLeading) {
            StagePalette.background
            Image(uiImage: image)
                .resizable()
                .interpolation(.medium)
                .frame(width: drawnW, height: drawnH)
                .offset(x: originX, y: originY)
        }
        .frame(width: containerSize.width, height: containerSize.height)
        .clipped()
    }

    // MARK: - Transition & Empty Placeholders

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
                        ? (remote.isLoading ? "正在等待远端首帧…" : "正在准备全屏画面…")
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

    // MARK: - Gesture Wiring & Lifecycle

    private func configureGestureCallbacks() {
        var cbs = RemoteGestureCallbacks()
        cbs.onViewportChanged = { next in
            viewportTransform = next
            store.setViewportTransform(next)
        }
        cbs.onPointerDelta = { dx, dy in
            let token = store.snapshot.remote.routeToken
            if token != 0 {
                store.sendPointerDelta(routeToken: token, dx: dx, dy: dy)
            }
        }
        cbs.onRelativeMouseButton = { btn, down in
            let token = store.snapshot.remote.routeToken
            if token != 0 {
                store.sendRelativeMouseButton(routeToken: token, button: btn, down: down)
            }
        }
        cbs.onRelativeScroll = { dx, dy in
            let token = store.snapshot.remote.routeToken
            if token != 0 {
                store.sendRelativeScroll(routeToken: token, dx: dx, dy: dy)
            }
        }
        cbs.onAbsolutePointerMove = { nx, ny in
            store.sendPointerMove(normalizedX: nx, normalizedY: ny)
        }
        cbs.onAbsoluteMouseButton = { nx, ny, btn, down in
            store.sendMouseButton(normalizedX: nx, normalizedY: ny, button: btn, down: down)
        }
        cbs.onAbsoluteScroll = { nx, ny, dx, dy in
            if store.snapshot.remote.stream.active || store.remoteScreenshotIsUspLive {
                store.sendHotPathScroll(normalizedX: nx, normalizedY: ny, dx: dx, dy: dy)
            } else {
                store.sendRemoteScroll(dx: dx, dy: dy)
            }
        }
        cbs.onFallbackTap = { nx, ny, btn, count in
            guard let route = store.remoteScreenshotRoute else { return }
            store.sendRemoteClick(
                expectedRoute: route,
                frameSeq: store.activeRemoteFrameSeq,
                normalizedX: CGFloat(nx),
                normalizedY: CGFloat(ny),
                button: btn,
                count: count
            )
        }
        cbs.onHardwarePointerStateChanged = { active in
            if hardwarePointerActive != active {
                hardwarePointerActive = active
            }
        }
        cbs.onDragLockChanged = { locked in
            dragLocked = locked
        }
        cbs.onSwitchMonitor = { direction in
            cycleRemoteDisplay(direction: direction)
        }
        cbs.onToggleSoftKeyboard = {
            guard !store.snapshot.remote.viewOnly else { return }
            withAnimation(.easeOut(duration: 0.18)) {
                if store.snapshot.remote.screenLocked {
                    lockScreenBarDismissed.toggle()
                } else {
                    typing.toggle()
                }
            }
        }
        cbs.onInterruptReleaseAll = {
            releaseStickyModifiersOnly()
            store.releaseAllInput()
        }
        cbs.onUserActivity = {
            if hudVisible {
                scheduleHudAutoHide()
            }
        }
        cbs.onQueryCursorNormalized = {
            store.latestCursorNormalized()
        }
        gestureController.callbacks = cbs
    }

    private func enterForegroundSession() {
        isAppForeground = true
        UIApplication.shared.isIdleTimerDisabled = true
        store.setAppForeground(true)
        displayLinkDriver.start()
        audioController.activate(autoUnmuteOnHeadphones: store.autoUnmuteOnHeadphones) { shouldMute in
            if store.snapshot.remote.stream.audioSupported {
                store.setRemoteAudioMuted(shouldMute)
                showStageToast(shouldMute ? "耳机已断开，远端声音已静音" : "已接入耳机，自动开启远端声音")
            }
        }
        syncControlAndRelativeLock()
        triggerPngFallbackIfNeeded()
    }

    private func handleBackgroundOrResignActive(enteringBackground: Bool) {
        isAppForeground = false
        UIApplication.shared.isIdleTimerDisabled = false
        displayLinkDriver.stop()
        hudAutoHideTask?.cancel()
        handleInterrupt(.appBackground)
        // Synchronous drain + detach BEFORE iOS suspends GPU access (`NoGpuSubmitAfterDetach`).
        store.detachVideoSurfaceSync()
        if enteringBackground {
            store.setAppForeground(false)
            audioController.deactivate()
        }
    }

    private func resumeFromForeground() {
        guard !isAppForeground else { return }
        isAppForeground = true
        UIApplication.shared.isIdleTimerDisabled = true
        store.setAppForeground(true)
        displayLinkDriver.start()
        audioController.activate(autoUnmuteOnHeadphones: store.autoUnmuteOnHeadphones) { shouldMute in
            if store.snapshot.remote.stream.audioSupported {
                store.setRemoteAudioMuted(shouldMute)
            }
        }
        syncControlAndRelativeLock()
    }

    private func leaveSessionCompletely() {
        isAppForeground = false
        UIApplication.shared.isIdleTimerDisabled = false
        displayLinkDriver.stop()
        audioController.deactivate()
        hudAutoHideTask?.cancel()
        stageToastTask?.cancel()
        releaseStickyModifiersOnly()
        gestureController.interrupt(.appBackground)
        if remote.routeToken != 0 {
            store.setRelativeLock(routeToken: remote.routeToken, locked: false)
        }
        store.detachVideoSurfaceSync()
        store.stopRemoteStream()
        store.releaseAllInput()
    }

    private func exitViewer() {
        leaveSessionCompletely()
        dismiss()
    }

    // MARK: - HUD Auto-Hide & Toast

    private func scheduleHudAutoHide() {
        hudAutoHideTask?.cancel()
        guard !shouldPauseHudAutoHide else { return }
        hudAutoHideTask = Task { @MainActor in
            try? await Task.sleep(nanoseconds: 2_500_000_000)
            guard !Task.isCancelled, !shouldPauseHudAutoHide else { return }
            withAnimation(.easeOut(duration: 0.22)) {
                hudVisible = false
            }
        }
    }

    private func showStageToast(_ message: String) {
        stageToast = message
        stageToastTask?.cancel()
        stageToastTask = Task { @MainActor in
            try? await Task.sleep(nanoseconds: 1_100_000_000)
            guard !Task.isCancelled else { return }
            withAnimation(.easeOut(duration: 0.2)) {
                stageToast = nil
            }
        }
    }

    // MARK: - Viewport Zoom & Soft-Keyboard Cursor Focus Auto-Zoom

    private func resetViewportTransform() {
        var next = ViewportTransformState()
        next.reset()
        viewportTransform = next
        gestureController.syncViewport(next, notify: false)
        store.setViewportTransform(next)
    }

    private func applyKeyboardAutoFocusZoom(keyboardHeight: CGFloat) {
        guard typing || showLockScreenBar, drawableSize.height > 100 else { return }
        if preKeyboardViewport == nil {
            preKeyboardViewport = viewportTransform
        }
        let cursorNorm = store.latestCursorNormalized() ?? CGPoint(x: 0.5, y: 0.5)
        let kbFrac = min(max(keyboardHeight / max(drawableSize.height, 1), 0.25), 0.62)
        // Push cursor into the upper visible center above the keyboard + input bar!
        let visibleTopHalfCenterY = max(0.16, (1.0 - kbFrac) * 0.48)
        let targetZoom: Float = max(viewportTransform.zoom, 2.0)
        let focused = ViewportTransformState.anchored(
            zoom: min(targetZoom, 2.4),
            sourceUV: cursorNorm,
            screenUV: CGPoint(x: 0.5, y: visibleTopHalfCenterY),
            srcSize: sourceFrameSize,
            dstSize: drawableSize
        )
        viewportTransform = focused
        gestureController.syncViewport(focused, notify: false)
        store.setViewportTransform(focused)
    }

    private func restoreViewportAfterKeyboard() {
        guard !typing && !showLockScreenBar, let saved = preKeyboardViewport else { return }
        preKeyboardViewport = nil
        viewportTransform = saved
        gestureController.syncViewport(saved, notify: false)
        store.setViewportTransform(saved)
    }

    // MARK: - Multi-Display Switching (3-Finger Swipe & 2D Mini Map)

    private func selectDisplay(_ idx: UInt32) {
        handleInterrupt(.targetSwitch)
        resetViewportTransform()
        store.startRemoteStream(
            route: remote.viewTarget,
            mode: stream.mode,
            displayIndex: idx,
            enableAudio: stream.audioSupported && !stream.audioMuted
        )
        if let disp = remote.displays.first(where: { $0.index == idx }) {
            let label = disp.name.isEmpty ? "显示器 \(idx + 1)" : disp.name
            let res = disp.width > 0 && disp.height > 0 ? " · \(disp.width)×\(disp.height)" : ""
            showStageToast("已切至 \(label)\(res)")
        } else {
            showStageToast("已切至显示器 \(idx + 1)")
        }
    }

    private func cycleRemoteDisplay(direction: RemoteMonitorSwitchDirection) {
        let count = max(remote.displays.count, remote.monitorCount)
        guard count > 1 else { return }
        let cur = Int(stream.displayIndex)
        let nextIdx = direction == .next
            ? (cur + 1) % count
            : (cur - 1 + count) % count
        selectDisplay(UInt32(nextIdx))
    }

    // MARK: - Personal Space In-Stream Collaboration (Zero Disconnect)

    private func startInStreamPhotoPicker() {
        guard let target = remote.viewTarget else { return }
        guard store.selectFileTarget(target) else { return }
        lockedCollabFileTarget = target
        pickingCollabPhotos = true
    }

    private func startInStreamFilePicker() {
        guard let target = remote.viewTarget else { return }
        guard store.selectFileTarget(target) else { return }
        lockedCollabFileTarget = target
        pickingCollabFiles = true
    }

    private func handlePickedCollabFiles(_ result: Result<[URL], Error>) {
        switch result {
        case .success(let urls):
            guard !urls.isEmpty else { return }
            guard let target = lockedCollabFileTarget, store.snapshot.files.fileTarget == target else {
                store.showNotice(level: "warn", message: "接收设备已变更，文件未发送")
                return
            }
            for url in urls {
                store.sendPickedFile(url: url, expectedTarget: target)
            }
            showStageToast("已投递 \(urls.count) 个文件至当前桌面收件箱")
        case .failure(let error):
            store.appendLog(level: "error", message: "选择文件失败: \(error.localizedDescription)")
        }
    }

    private func pushClipboardAndPaste() {
        store.pushLocalClipboard()
        showStageToast("已推送手机剪贴板并粘贴")
        let pasteMod = isTargetMac ? "MetaLeft" : "ControlLeft"
        Task { @MainActor in
            try? await Task.sleep(nanoseconds: 140_000_000)
            if store.canInteractWithRemote {
                store.sendRemoteHotkey(modifiers: [pasteMod], key: "KeyV")
            }
        }
    }

    // MARK: - Soft Keyboard, Shortcuts & Control Lease Synchronization

    private func commitSoftKeyboardText(_ text: String) {
        guard !text.isEmpty, canInteract else { return }
        // Lease-governed ControlMessage::InputText over zero-JSON C-ABI (`unbezel_ios_input_text`)
        store.sendRemoteInputTextDirect(text)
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

    private func handleInterrupt(_ reason: RemoteGestureInterrupt, notifyToast: String? = nil) {
        releaseStickyModifiersOnly()
        dragLocked = false
        gestureController.interrupt(reason)
        if let msg = notifyToast {
            showStageToast(msg)
        }
    }

    private func switchToWorkspaceItem(_ item: WorkspaceSwitcherItemUi) {
        guard !item.active else { return }
        handleInterrupt(.targetSwitch)
        resetViewportTransform()
        autoFallbackRequestedKey = ""
        store.switchWorkspaceTarget(item.targetKey)
    }

    private func handleOptionSpace() {
        handleInterrupt(.keyboardToggle)
        if !hudVisible {
            withAnimation(.easeOut(duration: 0.16)) { hudVisible = true }
            scheduleHudAutoHide()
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

    private func syncControlAndRelativeLock() {
        let token = remote.routeToken
        if canInteract, let route = remote.viewTarget {
            store.setRemoteControl(route: route, keyboardCapture: !(typing || showLockScreenBar))
            if token != 0 {
                store.setRelativeLock(routeToken: token, locked: isPointerMode)
            }
        } else {
            if token != 0 {
                store.setRelativeLock(routeToken: token, locked: false)
            }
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
              !remote.hasFrame,
              store.remoteScreenshot == nil,
              (remote.error ?? "").isEmpty else {
            return
        }
        let key = "\(route):\(remote.requestSeq)"
        guard autoFallbackRequestedKey != key else { return }
        autoFallbackRequestedKey = key
        store.refreshRemoteScreenshot()
    }
}
