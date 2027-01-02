import SwiftUI

struct ContentView: View {
    @EnvironmentObject private var store: UnbezelStore
    @Environment(\.horizontalSizeClass) private var sizeClass
    @State private var selectedSection: AppSection = .devices

    var body: some View {
        Group {
            if sizeClass == .regular {
                // iPad / wide landscape layout
                NavigationSplitView {
                    List(
                        AppSection.allCases,
                        selection: Binding<AppSection?>(
                            get: { selectedSection },
                            set: { if let value = $0 { selectedSection = value } }
                        )
                    ) { section in
                        Label(section.rawValue, systemImage: section.icon)
                            .badge(badge(in: section))
                            .tag(section)
                    }
                    .navigationTitle("Unbezel")
                    .safeAreaInset(edge: .bottom) {
                        sidebarStatusFooter
                    }
                } detail: {
                    NavigationStack {
                        detailView(for: selectedSection)
                    }
                }
            } else {
                // The system bar is replaced, the TabView still keeps each page's state.
                TabView(selection: $selectedSection) {
                    ForEach(AppSection.allCases) { section in
                        NavigationStack {
                            detailView(for: section)
                                .safeAreaInset(edge: .bottom, spacing: 0) {
                                    MainTabBar(
                                        selection: $selectedSection,
                                        onPaper: section == .table,
                                        badge: { badge(in: $0) }
                                    )
                                }
                                .toolbar(.hidden, for: .tabBar)
                        }
                        .toolbar(.hidden, for: .tabBar)
                        .tag(section)
                    }
                }
            }
        }
        .tint(unbezelCobalt)
        .onReceive(NotificationCenter.default.publisher(for: UIPasteboard.changedNotification)) { _ in
            store.pasteboardDidChange()
        }
        .onChange(of: store.snapshot.personal.pending?.token) { token in
            if token != nil { selectedSection = .devices }
        }
        .onChange(of: store.pendingRemoteDeepLinkQuery) { query in
            if query != nil { selectedSection = .devices }
        }
        .alert(
            item: Binding(
                get: { store.snapshot.table.invitation },
                set: { _ in }
            )
        ) { invite in
            Alert(
                title: Text("加入「\(invite.title)」？"),
                message: Text("\(invite.name) · \(invite.code)\n你的个人设备都可访问这张茶几。对方无法使用你的剪贴板、文件直传或设备控制。"),
                primaryButton: .default(Text("加入茶几")) {
                    store.dispatchAction("table_respond_invite", ["token": invite.token, "accept": true])
                },
                secondaryButton: .cancel(Text("拒绝")) {
                    store.dispatchAction("table_respond_invite", ["token": invite.token, "accept": false])
                }
            )
        }
        .sheet(isPresented: $store.showUpdateSheet) {
            if let release = store.availableRelease {
                UpdatePromptSheet(release: release)
                    .environmentObject(store)
                    .presentationDetents([.medium, .large])
            }
        }
        .overlay(alignment: .top) {
            if let notice = store.activeNotice {
                UnbezelNoticeBanner(notice: notice) {
                    store.dismissNotice()
                }
                .padding(.horizontal, 14)
                .padding(.top, 8)
                .transition(.move(edge: .top).combined(with: .opacity))
            }
        }
        .animation(.easeOut(duration: 0.2), value: store.activeNotice?.id)
    }

    /// Whatever a page announces is already in view while that page is open.
    private func badge(in section: AppSection) -> Int {
        guard section != selectedSection else { return 0 }
        switch section {
        case .devices: return 0
        case .table: return store.snapshot.table.unreadTotal
        case .transfers: return store.snapshot.files.parkedItems.count
        }
    }

    @ViewBuilder
    private func detailView(for section: AppSection) -> some View {
        switch section {
        case .devices: DevicesView()
        case .table: CoffeeTableView()
        case .transfers: TransfersView()
        }
    }

    private var sidebarStatusFooter: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Circle()
                    .fill(store.canShare ? Color.green : Color.secondary)
                    .frame(width: 8, height: 8)
                Text(store.snapshot.personal.deviceCountText)
                    .font(.caption.weight(.semibold))
            }
            Text("\(store.deviceFormFactor) · v\(store.currentAppVersion)")
                .font(.caption2)
                .foregroundStyle(.secondary)
            if store.snapshot.relay.enabled {
                HStack(spacing: 5) {
                    Image(systemName: "globe")
                        .font(.caption2)
                        .foregroundStyle(relayStateColor(store.snapshot.relay.state))
                    Text("跨网：\(store.snapshot.relay.statusLabel)")
                        .font(.caption2)
                        .foregroundStyle(UnbezelPalette.secondary)
                        .lineLimit(1)
                }
            }
            if store.hasUpdateNotice, let release = store.availableRelease {
                Button {
                    store.showUpdateSheet = true
                } label: {
                    Text("发现新版本 v\(release.version)")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(unbezelCobalt)
                }
                .buttonStyle(.plain)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(.ultraThinMaterial)
    }
}

// MARK: - Settings

private func relayStateColor(_ state: String) -> Color {
    switch state {
    case "connected", "online", "ready":
        return UnbezelPalette.ok
    case "connecting", "standby":
        return unbezelCobalt
    case "error", "auth_failed":
        return UnbezelPalette.warn
    default:
        return UnbezelPalette.secondary
    }
}

struct UnbezelNoticeBanner: View {
    let notice: UiNotice
    let onDismiss: () -> Void

    private var tint: Color {
        switch notice.level {
        case "ok": return UnbezelPalette.ok
        case "warn": return UnbezelPalette.warn
        case "error": return UnbezelPalette.error
        default: return unbezelCobalt
        }
    }

    private var icon: String {
        switch notice.level {
        case "ok": return "checkmark.circle.fill"
        case "warn": return "exclamationmark.triangle.fill"
        case "error": return "xmark.octagon.fill"
        default: return "info.circle.fill"
        }
    }

    var body: some View {
        Button(action: onDismiss) {
            HStack(spacing: 8) {
                Image(systemName: icon)
                    .font(.subheadline)
                    .foregroundStyle(tint)
                Text(notice.message)
                    .font(.footnote.weight(.medium))
                    .foregroundStyle(UnbezelPalette.ink)
                    .multilineTextAlignment(.leading)
                    .lineLimit(3)
                Spacer(minLength: 4)
                Image(systemName: "xmark")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(UnbezelPalette.secondary)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 10)
            .frame(maxWidth: 520, minHeight: 44)
            .background(UnbezelPalette.surface, in: RoundedRectangle(cornerRadius: 14))
            .overlay { RoundedRectangle(cornerRadius: 14).strokeBorder(tint.opacity(0.35)) }
            .shadow(color: Color(hex: 0x0F172A).opacity(0.12), radius: 10, y: 4)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(notice.message)
    }
}

struct SettingsView: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var showDesktopClipboardSetup = false
    @State private var showSmsOtpSetup = false
    @State private var shortcutsLaunchError: String?
    @State private var leavingSpace = false

    var body: some View {
        ScrollView {
            VStack(spacing: 12) {
                RelaySettingsCard()
                remoteExperienceCard
                capabilitiesCard
                desktopClipboardGuideCard
                smsOtpGuideCard
                appVersionCard
                DisclosureGroup("本机信息") {
                    VStack(spacing: 8) {
                        LabeledContent("设备名称", value: store.localDeviceName)
                        LabeledContent("设备 ID", value: store.localDeviceId)
                        LabeledContent("局域网 IP", value: store.lanIp)
                        LabeledContent("屏幕规格", value: store.displaySummary)
                    }
                    .font(.subheadline).foregroundStyle(.secondary).padding(.top, 8)
                }
                .unbezelCard()
                NavigationLink {
                    LogsView()
                } label: {
                    HStack(spacing: 10) {
                        Label("网络与日志", systemImage: "network")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(UnbezelPalette.ink)
                        Spacer()
                        Text(networkDiagSummary)
                            .font(.caption)
                            .foregroundStyle(UnbezelPalette.secondary)
                            .lineLimit(1)
                        Image(systemName: "chevron.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(UnbezelPalette.secondary)
                    }
                    .frame(minHeight: 44)
                    .unbezelCard()
                }
                .buttonStyle(.plain)
                if store.snapshot.personal.joined {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("个人空间")
                            .font(.headline)
                        Text("退出后本机将停止与其他个人设备同步，已接收的本地文件会保留。")
                            .font(.caption)
                            .foregroundStyle(UnbezelPalette.secondary)
                        Button(role: .destructive) {
                            leavingSpace = true
                        } label: {
                            Text("本机退出个人空间")
                                .frame(maxWidth: .infinity, minHeight: 44)
                        }
                        .buttonStyle(.bordered)
                    }
                    .unbezelCard()
                }
            }
            .padding(14)
            .frame(maxWidth: 720)
            .frame(maxWidth: .infinity)
        }
        .background(UnbezelPalette.page)
        .navigationTitle("设置")
        .toolbar(.hidden, for: .tabBar)
        .sheet(isPresented: $showDesktopClipboardSetup) {
            DesktopClipboardSetupSheet()
                .environmentObject(store)
                .presentationDetents([.large])
        }
        .sheet(isPresented: $showSmsOtpSetup) {
            SmsOtpSetupSheet()
                .environmentObject(store)
                .presentationDetents([.large])
        }
        .alert("本机退出个人空间？", isPresented: $leavingSpace) {
            Button("退出", role: .destructive) { store.dispatchAction("leave_space") }
            Button("取消", role: .cancel) {}
        } message: {
            Text(store.snapshot.personal.leaveSpaceWarning)
        }
    }

    private var networkDiagSummary: String {
        let reachableCount = store.snapshot.personal.members.filter(\.reachable).count
        if reachableCount > 0 {
            return "\(reachableCount) 台可达 · \(store.logs.count) 条日志"
        }
        return "\(store.logs.count) 条日志"
    }

    private var remoteExperienceCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            Label("远控体验与离席提醒", systemImage: "display")
                .font(.headline)

            Toggle(
                isOn: Binding(
                    get: { store.snapshot.awayDesktopNotificationsEnabled },
                    set: { store.setAwayDesktopNotifications($0) }
                )
            ) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("离席接收电脑重要提醒（仅应用名，不含正文）")
                        .font(.subheadline)
                    Text("默认关闭。开启后，仅在电脑端收到提醒时同步应用名元数据，绝不传输或落盘消息正文。")
                        .font(.caption)
                        .foregroundStyle(UnbezelPalette.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .frame(minHeight: 44)

            Divider()

            Toggle(isOn: $store.autoUnmuteOnHeadphones) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("连接耳机时自动开启远端声音")
                        .font(.subheadline)
                    Text("远控默认静音；接入有线或蓝牙耳机时自动开启远端桌面声音，拔出耳机自动恢复静音。")
                        .font(.caption)
                        .foregroundStyle(UnbezelPalette.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .frame(minHeight: 44)

            Divider()

            HStack(alignment: .top, spacing: 8) {
                Image(systemName: "bolt.circle.fill")
                    .font(.subheadline)
                    .foregroundStyle(unbezelCobalt)
                    .padding(.top, 2)
                Text("已注册系统快捷入口「打开远控桌面」：可通过 Siri、快捷指令、控制中心或锁屏小组件一键直达个人空间电脑。")
                    .font(.caption)
                    .foregroundStyle(UnbezelPalette.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .unbezelCard()
    }

    private var capabilitiesCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            Label("远程访问", systemImage: "shield.lefthalf.filled")
                .font(.headline)

            Text("传文件和同步剪贴板无需开启此权限。")
                .font(.caption)
                .foregroundStyle(.secondary)

            Toggle(
                "允许已连接的设备截取本应用画面并读取状态",
                isOn: Binding(
                    get: { store.allowAgent },
                    set: { store.updateAllowAgent($0) }
                )
            )
            .font(.subheadline)
        }
        .unbezelCard()
    }

    private var desktopClipboardGuideCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Label("电脑截图与剪贴板（快捷指令）", systemImage: "doc.on.clipboard")
                    .font(.headline)
                Spacer(minLength: 8)
                Text(store.lastDesktopClipboardPullSummary.isEmpty ? "快捷指令" : "已使用")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(
                        store.lastDesktopClipboardPullSummary.isEmpty ? Color.secondary : Color.green
                    )
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(
                        (store.lastDesktopClipboardPullSummary.isEmpty
                            ? UnbezelPalette.muted
                            : Color.green.opacity(0.12)),
                        in: Capsule()
                    )
            }

            Text("在电脑通过飞书、微信或系统截图后，配合快捷指令「打开微信/飞书时」或操作按钮自动调用「获取电脑剪贴板」，即可在手机聊天框直接粘贴图片或文本。")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            if !store.lastDesktopClipboardPullSummary.isEmpty {
                Text(store.lastDesktopClipboardPullSummary)
                    .font(.caption)
                    .foregroundStyle(unbezelCobalt)
            }

            HStack(spacing: 10) {
                Button {
                    shortcutsLaunchError = nil
                    showDesktopClipboardSetup = true
                } label: {
                    Label("配置与测试", systemImage: "wand.and.stars")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)

                Button {
                    shortcutsLaunchError = nil
                    Task {
                        let opened = await store.openShortcutsCreateAutomation()
                        if !opened {
                            shortcutsLaunchError = "未检测到系统「快捷指令」App，请先在 App Store 恢复安装。"
                        }
                    }
                } label: {
                    Label("新建自动化", systemImage: "arrow.up.forward.app")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
            }
        }
        .unbezelCard()
    }

    private var smsOtpGuideCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Label("短信验证码自动同步", systemImage: "key.radiowaves.forward")
                    .font(.headline)
                Spacer(minLength: 8)
                Text(store.lastOtpSyncSummary.isEmpty ? "快捷指令" : "已启用")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(store.lastOtpSyncSummary.isEmpty ? Color.secondary : Color.green)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(
                        (store.lastOtpSyncSummary.isEmpty ? UnbezelPalette.muted : Color.green.opacity(0.12)),
                        in: Capsule()
                    )
            }

            Text("导入官方模板「Unbezel 同步短信验证码」并打开其中的「自动化」开关后，收到验证码短信将自动复制并同步给在线个人设备。")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            if !store.lastOtpSyncSummary.isEmpty {
                Text(store.lastOtpSyncSummary)
                    .font(.caption)
                    .foregroundStyle(unbezelCobalt)
            }

            if let shortcutsLaunchError {
                Text(shortcutsLaunchError)
                    .font(.caption)
                    .foregroundStyle(.orange)
            }

            HStack(spacing: 10) {
                Button {
                    shortcutsLaunchError = nil
                    showSmsOtpSetup = true
                } label: {
                    Label("快速配置", systemImage: "wand.and.stars")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)

                Button {
                    shortcutsLaunchError = nil
                    Task {
                        let opened = await store.openSmsOtpShortcutEditor()
                        if !opened {
                            shortcutsLaunchError = "未检测到系统「快捷指令」App，请先在 App Store 恢复安装。"
                        }
                    }
                } label: {
                    Label("打开模板", systemImage: "arrow.up.forward.app")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
            }
        }
        .unbezelCard()
    }

    private var appVersionCard: some View {
        HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 2) {
                Text("Unbezel v\(store.currentAppVersion)")
                    .font(.subheadline.weight(.semibold))
                    .lineLimit(1)
                Text(updateStatusLine)
                    .font(.caption)
                    .foregroundStyle(updateStatusColor)
                    .lineLimit(1)
            }
            Spacer(minLength: 8)
            if let release = store.availableRelease {
                Button("更新 v\(release.version)") {
                    store.showUpdateSheet = true
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)
            } else {
                Button {
                    Task { await store.checkForUpdates(manual: true) }
                } label: {
                    if case .checking = store.updateState {
                        Text("检查中...")
                    } else {
                        Text("检查更新")
                    }
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .disabled(store.updateState == .checking)
            }
        }
        .frame(minHeight: 36)
        .unbezelCard()
    }

    private var updateStatusLine: String {
        switch store.updateState {
        case .idle:
            return "Build \(store.currentBuildNumber) · 通过 TestFlight 获取更新"
        case .checking:
            return "正在检查新版本..."
        case .upToDate:
            return "当前已是最新版本"
        case .available:
            return "通过 TestFlight 更新"
        case .failed(let message):
            return "检查失败：\(message)"
        }
    }

    private var updateStatusColor: Color {
        switch store.updateState {
        case .upToDate:
            return .green
        case .available:
            return unbezelCobalt
        case .failed:
            return .orange
        case .idle, .checking:
            return .secondary
        }
    }

}

// MARK: - Cross-WAN Relay Settings

private struct RelaySettingsCard: View {
    @EnvironmentObject private var store: UnbezelStore

    @State private var modeDraft: String = "custom"
    @State private var nodeNameDraft: String = ""
    @State private var controlAddrDraft: String = ""
    @State private var tlsPinDraft: String = ""
    @State private var bearerTokenDraft: String = ""
    @State private var showEnablePrivacyConfirm = false
    @State private var showImportSheet = false
    @State private var showSecurityInfo = false
    @State private var hydrated = false
    @State private var lastSyncedMode: String = ""
    @State private var lastSyncedNodeName: String = ""
    @State private var lastSyncedControlAddr: String = ""
    @State private var lastSyncedTlsPin: String = ""

    private var relay: RelayUiSnapshot { store.snapshot.relay }

    private var hasUnsavedTextEdits: Bool {
        modeDraft != relay.mode
            || nodeNameDraft.trimmingCharacters(in: .whitespacesAndNewlines) != relay.nodeName
            || controlAddrDraft.trimmingCharacters(in: .whitespacesAndNewlines) != relay.controlAddr
            || tlsPinDraft.trimmingCharacters(in: .whitespacesAndNewlines) != relay.tlsSha256Pin
            || !bearerTokenDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 8) {
                Label("跨网连接", systemImage: "globe")
                    .font(.headline)
                Spacer(minLength: 6)
                Text(relay.statusLabel)
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(relayStateColor(relay.state))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(relayStateColor(relay.state).opacity(0.12), in: Capsule())
            }

            Toggle(
                isOn: Binding(
                    get: { relay.enabled },
                    set: { newValue in
                        if newValue && !relay.enabled {
                            showEnablePrivacyConfirm = true
                        } else if !newValue {
                            saveConfig(enabled: false)
                        }
                    }
                )
            ) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("启用跨网连接")
                        .font(.subheadline.weight(.semibold))
                    Text("跨网恢复已配对个人设备连接，绝不混入附近设备。")
                        .font(.caption)
                        .foregroundStyle(UnbezelPalette.secondary)
                }
            }
            .frame(minHeight: 44)

            Picker("连接方式", selection: $modeDraft) {
                Text("自建中继节点").tag("custom")
                Text("官方云服务（即将开放）").tag("official")
            }
            .pickerStyle(.segmented)
            .onChange(of: modeDraft) { newMode in
                if hydrated && newMode != relay.mode {
                    saveConfig(enabled: relay.enabled, modeOverride: newMode)
                }
            }

            if modeDraft == "official" {
                Text("官方云服务即将开放。目前请切换至「自建中继节点」，并填写或一键导入 unbezel-relay:// 配置链接。")
                    .font(.caption)
                    .foregroundStyle(UnbezelPalette.secondary)
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(UnbezelPalette.muted, in: RoundedRectangle(cornerRadius: 10))
            } else {
                HStack(spacing: 8) {
                    Button {
                        showImportSheet = true
                    } label: {
                        Label("导入链接", systemImage: "link.badge.plus")
                    }
                    .buttonStyle(ActionButtonStyle())

                    Button {
                        store.exportRelayUri()
                    } label: {
                        Label("复制链接", systemImage: "doc.on.doc")
                    }
                    .buttonStyle(ActionButtonStyle())
                    .disabled(relay.controlAddr.isEmpty && controlAddrDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }

                VStack(alignment: .leading, spacing: 8) {
                    relayField(title: "节点名称（可选）", placeholder: "例如：家中中继", text: $nodeNameDraft, monospaced: false)
                    relayField(title: "控制地址", placeholder: "relay.example.com:443", text: $controlAddrDraft, monospaced: true)
                    relayField(title: "TLS SHA-256 指纹（可选）", placeholder: "64 位十六进制指纹", text: $tlsPinDraft, monospaced: true)

                    VStack(alignment: .leading, spacing: 4) {
                        HStack {
                            Text("访问令牌")
                                .font(.caption.weight(.medium))
                                .foregroundStyle(UnbezelPalette.secondary)
                            Spacer()
                            if relay.hasToken {
                                Button("清除已保存令牌") {
                                    bearerTokenDraft = ""
                                    saveConfig(enabled: relay.enabled, clearToken: true)
                                }
                                .font(.caption.weight(.medium))
                                .foregroundStyle(UnbezelPalette.warn)
                            }
                        }
                        SecureField(
                            relay.hasToken ? "已保存访问令牌（留空保持不变）" : "输入 Bearer Token",
                            text: $bearerTokenDraft
                        )
                        .font(.system(.subheadline, design: .monospaced))
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .padding(.horizontal, 12)
                        .frame(minHeight: 44)
                        .background(UnbezelPalette.muted, in: RoundedRectangle(cornerRadius: 10))
                        .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(UnbezelPalette.borderStrong) }
                    }
                }

                HStack(spacing: 8) {
                    Button {
                        saveConfig(enabled: relay.enabled)
                    } label: {
                        Text(hasUnsavedTextEdits ? "保存配置" : "已保存")
                    }
                    .buttonStyle(ActionButtonStyle(primary: hasUnsavedTextEdits))

                    Button {
                        let addr = controlAddrDraft.trimmingCharacters(in: .whitespacesAndNewlines)
                        let pin = tlsPinDraft.trimmingCharacters(in: .whitespacesAndNewlines)
                        let tok = bearerTokenDraft.trimmingCharacters(in: .whitespacesAndNewlines)
                        store.testRelayConnection(
                            controlAddr: addr.isEmpty ? nil : addr,
                            tlsSha256Pin: pin.isEmpty ? nil : pin,
                            bearerToken: tok.isEmpty ? nil : tok
                        )
                    } label: {
                        HStack(spacing: 6) {
                            if relay.probing {
                                ProgressView().controlSize(.small)
                                Text("探测中…")
                            } else {
                                Image(systemName: "waveform.path.ecg")
                                Text("检测连通性")
                            }
                        }
                    }
                    .buttonStyle(ActionButtonStyle())
                    .disabled(relay.probing)
                }

                probeStatusStrip
            }

            Divider()

            VStack(spacing: 6) {
                relayPolicyToggle(
                    title: "按需接通",
                    subtitle: "空闲时仅维持轻量在线心跳，进入画面或发文件时再自动建链",
                    isOn: Binding(
                        get: { relay.onDemandOnly },
                        set: { savePreferences(enabled: relay.enabled, onDemandOnlyOverride: $0) }
                    )
                )
                relayPolicyToggle(
                    title: "回局域网自动切回直连",
                    subtitle: "回到同一局域网且无活跃输入时自动无感升级回局域网直连",
                    isOn: Binding(
                        get: { relay.autoUpgradeLan },
                        set: { savePreferences(enabled: relay.enabled, autoUpgradeLanOverride: $0) }
                    )
                )
                relayPolicyToggle(
                    title: "P2P 跨网直连",
                    subtitle: "优先通过 UDP 打洞建立端到端直连，不可达时无感回退中继转发",
                    isOn: Binding(
                        get: { relay.enableP2p },
                        set: { savePreferences(enabled: relay.enabled, enableP2pOverride: $0) }
                    )
                )
            }

            DisclosureGroup("安全与隐私说明", isExpanded: $showSecurityInfo) {
                Text("跨网通道全程使用端到端 mTLS 1.3 加密，中继节点无法解密你的剪贴板、文件或屏幕画面。访问令牌单独存储在隔离安全目录中，绝不写入运行日志或诊断信息；中继不可用时不影响局域网直连功能。")
                    .font(.caption)
                    .foregroundStyle(UnbezelPalette.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.top, 6)
            }
            .font(.footnote.weight(.medium))
            .foregroundStyle(UnbezelPalette.secondary)
        }
        .unbezelCard()
        .onAppear { syncDraftsFromSnapshot(force: true) }
        .onChange(of: store.snapshot.relay) { _ in syncDraftsFromSnapshot(force: false) }
        .alert("启用跨网连接？", isPresented: $showEnablePrivacyConfirm) {
            Button("确认启用") {
                if !relay.controlAddr.isEmpty {
                    savePreferences(enabled: true)
                } else {
                    saveConfig(enabled: true)
                }
            }
            Button("取消", role: .cancel) {}
        } message: {
            Text("开启后，已配对且未暂停的个人设备可通过加密跨网通道恢复连接；远程操控遵循独立授权，访问令牌仅保存在安全目录中，绝不写入日志。")
        }
        .sheet(isPresented: $showImportSheet) {
            ImportRelayUriSheet { uri in
                store.importRelayUri(uri)
            }
            .presentationDetents([.medium])
        }
    }

    @ViewBuilder
    private var probeStatusStrip: some View {
        let probe = relay.lastProbe
        let errText = probe?.error ?? relay.error
        if probe != nil || relay.tlsRttMs != nil || relay.udpRttMs != nil || (errText != nil && !errText!.isEmpty) {
            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: 6) {
                    if let probe {
                        let tlsText = probe.tlsRttMs.map { String(format: "TLS %.0fms", $0) } ?? (probe.tlsOk ? "TLS 正常" : "TLS 失败")
                        statusPill(tlsText, ok: probe.tlsOk)
                        statusPill(probe.authOk ? "鉴权通过" : "鉴权失败", ok: probe.authOk)
                        let udpText = probe.udpRttMs.map { String(format: "UDP %.0fms", $0) } ?? (probe.udpOk ? "UDP 正常" : "UDP 失败")
                        statusPill(udpText, ok: probe.udpOk)
                    } else {
                        if let tls = relay.tlsRttMs {
                            statusPill(String(format: "TLS %.0fms", tls), ok: true)
                        }
                        if let udp = relay.udpRttMs {
                            statusPill(String(format: "UDP %.0fms", udp), ok: true)
                        }
                        if relay.onlinePeerCount > 0 {
                            statusPill("在线对端 \(relay.onlinePeerCount)", ok: true)
                        }
                    }
                    Spacer(minLength: 0)
                }
                if let errText, !errText.isEmpty {
                    Text(errText)
                        .font(.caption)
                        .foregroundStyle(UnbezelPalette.warn)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(UnbezelPalette.muted, in: RoundedRectangle(cornerRadius: 10))
        }
    }

    private func statusPill(_ text: String, ok: Bool) -> some View {
        HStack(spacing: 4) {
            Image(systemName: ok ? "checkmark.circle.fill" : "exclamationmark.circle.fill")
                .font(.caption2)
            Text(text)
                .font(.caption2.weight(.semibold))
                .lineLimit(1)
        }
        .foregroundStyle(ok ? UnbezelPalette.ok : UnbezelPalette.warn)
        .padding(.horizontal, 8)
        .padding(.vertical, 4)
        .background((ok ? UnbezelPalette.okSoft : UnbezelPalette.warnSoft), in: Capsule())
    }

    private func relayField(title: String, placeholder: String, text: Binding<String>, monospaced: Bool) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title)
                .font(.caption.weight(.medium))
                .foregroundStyle(UnbezelPalette.secondary)
            TextField(placeholder, text: text)
                .font(monospaced ? .system(.subheadline, design: .monospaced) : .subheadline)
                .textInputAutocapitalization(monospaced ? .never : .sentences)
                .autocorrectionDisabled(monospaced)
                .padding(.horizontal, 12)
                .frame(minHeight: 44)
                .background(UnbezelPalette.muted, in: RoundedRectangle(cornerRadius: 10))
                .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(UnbezelPalette.borderStrong) }
        }
    }

    private func relayPolicyToggle(title: String, subtitle: String, isOn: Binding<Bool>) -> some View {
        Toggle(isOn: isOn) {
            VStack(alignment: .leading, spacing: 2) {
                Text(title).font(.subheadline)
                Text(subtitle)
                    .font(.caption)
                    .foregroundStyle(UnbezelPalette.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .frame(minHeight: 44)
    }

    private func syncDraftsFromSnapshot(force: Bool) {
        if force || !hydrated {
            modeDraft = relay.mode.isEmpty ? "custom" : relay.mode
            nodeNameDraft = relay.nodeName
            controlAddrDraft = relay.controlAddr
            tlsPinDraft = relay.tlsSha256Pin
            lastSyncedMode = modeDraft
            lastSyncedNodeName = relay.nodeName
            lastSyncedControlAddr = relay.controlAddr
            lastSyncedTlsPin = relay.tlsSha256Pin
            hydrated = true
            return
        }
        let nextMode = relay.mode.isEmpty ? "custom" : relay.mode
        if nextMode != lastSyncedMode {
            modeDraft = nextMode
            lastSyncedMode = nextMode
        }
        if relay.nodeName != lastSyncedNodeName {
            nodeNameDraft = relay.nodeName
            lastSyncedNodeName = relay.nodeName
        }
        if relay.controlAddr != lastSyncedControlAddr {
            controlAddrDraft = relay.controlAddr
            lastSyncedControlAddr = relay.controlAddr
        }
        if relay.tlsSha256Pin != lastSyncedTlsPin {
            tlsPinDraft = relay.tlsSha256Pin
            lastSyncedTlsPin = relay.tlsSha256Pin
        }
    }

    private func savePreferences(
        enabled: Bool,
        onDemandOnlyOverride: Bool? = nil,
        autoUpgradeLanOverride: Bool? = nil,
        enableP2pOverride: Bool? = nil
    ) {
        _ = store.saveRelayConfig(
            enabled: enabled,
            mode: relay.mode.isEmpty ? "custom" : relay.mode,
            controlAddr: relay.controlAddr.trimmingCharacters(in: .whitespacesAndNewlines),
            tlsSha256Pin: relay.tlsSha256Pin.trimmingCharacters(in: .whitespacesAndNewlines),
            nodeName: relay.nodeName.trimmingCharacters(in: .whitespacesAndNewlines),
            bearerToken: nil,
            clearToken: false,
            onDemandOnly: onDemandOnlyOverride ?? relay.onDemandOnly,
            syncClipboardOverWan: true,
            autoUpgradeLan: autoUpgradeLanOverride ?? relay.autoUpgradeLan,
            enableP2p: enableP2pOverride ?? relay.enableP2p
        )
    }

    private func saveConfig(
        enabled: Bool,
        modeOverride: String? = nil,
        clearToken: Bool = false,
        onDemandOnlyOverride: Bool? = nil,
        syncClipboardOverride: Bool? = nil,
        autoUpgradeLanOverride: Bool? = nil,
        enableP2pOverride: Bool? = nil
    ) {
        let tokenToSend = bearerTokenDraft.trimmingCharacters(in: .whitespacesAndNewlines)
        let ok = store.saveRelayConfig(
            enabled: enabled,
            mode: modeOverride ?? modeDraft,
            controlAddr: controlAddrDraft.trimmingCharacters(in: .whitespacesAndNewlines),
            tlsSha256Pin: tlsPinDraft.trimmingCharacters(in: .whitespacesAndNewlines),
            nodeName: nodeNameDraft.trimmingCharacters(in: .whitespacesAndNewlines),
            bearerToken: clearToken ? nil : (tokenToSend.isEmpty ? nil : tokenToSend),
            clearToken: clearToken,
            onDemandOnly: onDemandOnlyOverride ?? relay.onDemandOnly,
            syncClipboardOverWan: syncClipboardOverride ?? relay.syncClipboardOverWan,
            autoUpgradeLan: autoUpgradeLanOverride ?? relay.autoUpgradeLan,
            enableP2p: enableP2pOverride ?? relay.enableP2p
        )
        if ok {
            bearerTokenDraft = ""
        }
    }
}

private struct ImportRelayUriSheet: View {
    @Environment(\.dismiss) private var dismiss
    @State private var uriText: String = ""
    let onImport: (String) -> Bool

    var body: some View {
        NavigationStack {
            VStack(alignment: .leading, spacing: 14) {
                Text("粘贴其他设备导出的 unbezel-relay:// 跨网配置链接，将自动填入控制地址、证书指纹与访问令牌。")
                    .font(.subheadline)
                    .foregroundStyle(UnbezelPalette.secondary)

                TextField("unbezel-relay://...", text: $uriText, axis: .vertical)
                    .lineLimit(3...6)
                    .font(.system(.subheadline, design: .monospaced))
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .padding(12)
                    .background(UnbezelPalette.muted, in: RoundedRectangle(cornerRadius: 12))
                    .overlay { RoundedRectangle(cornerRadius: 12).strokeBorder(UnbezelPalette.borderStrong) }

                HStack(spacing: 10) {
                    Button {
                        if let clip = UIPasteboard.general.string {
                            uriText = clip.trimmingCharacters(in: .whitespacesAndNewlines)
                        }
                    } label: {
                        Label("粘贴剪贴板", systemImage: "doc.on.clipboard")
                    }
                    .buttonStyle(ActionButtonStyle())

                    Button {
                        if onImport(uriText) {
                            dismiss()
                        }
                    } label: {
                        Text("导入配置")
                    }
                    .buttonStyle(ActionButtonStyle(primary: true))
                    .disabled(uriText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
                Spacer(minLength: 0)
            }
            .padding()
            .background(UnbezelPalette.surface)
            .navigationTitle("导入跨网配置链接")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("取消") { dismiss() }
                }
            }
        }
        .tint(unbezelCobalt)
    }
}

// MARK: - Network Diagnostics & Logs

private struct LogsView: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var copied = false

    private var relay: RelayUiSnapshot { store.snapshot.relay }
    private var members: [PersonalMemberUi] { store.snapshot.personal.members }

    var body: some View {
        List {
            Section("跨网中继状态") {
                LabeledContent("状态", value: relay.statusLabel)
                LabeledContent("模式", value: relay.mode == "official" ? "官方云服务" : "自建中继节点")
                if !relay.controlAddr.isEmpty {
                    LabeledContent("控制地址") {
                        Text(relay.controlAddr).font(.caption.monospaced())
                    }
                }
                if let tls = relay.tlsRttMs {
                    LabeledContent("TLS 延迟", value: String(format: "%.0f ms", tls))
                }
                if let udp = relay.udpRttMs {
                    LabeledContent("UDP 延迟", value: String(format: "%.0f ms", udp))
                }
                if relay.enabled {
                    LabeledContent("跨网在线对端", value: "\(relay.onlinePeerCount) 台")
                }
                if let err = relay.error, !err.isEmpty {
                    Text(err)
                        .font(.caption)
                        .foregroundStyle(UnbezelPalette.warn)
                }
            }

            Section("设备连接路径与延迟") {
                if members.isEmpty {
                    Text("尚未加入个人空间或暂无其他设备")
                        .font(.caption)
                        .foregroundStyle(UnbezelPalette.secondary)
                } else {
                    ForEach(members) { member in
                        VStack(alignment: .leading, spacing: 4) {
                            HStack(spacing: 8) {
                                Image(systemName: iconForPlatformKind(member.platformKind))
                                    .foregroundStyle(member.reachable ? unbezelCobalt : UnbezelPalette.secondary)
                                Text(member.displayName)
                                    .font(.subheadline.weight(.semibold))
                                Spacer()
                                Text(member.statusText)
                                    .font(.caption.weight(.medium))
                                    .foregroundStyle(member.online ? UnbezelPalette.ok : UnbezelPalette.secondary)
                            }
                            HStack(spacing: 8) {
                                Text(pathSummary(for: member))
                                    .font(.caption.monospaced())
                                    .foregroundStyle(UnbezelPalette.secondary)
                                Spacer()
                                if let rtt = member.rttMs, !member.connectionPathLabel.contains("ms") {
                                    Text(String(format: "%.0f ms", rtt))
                                        .font(.caption.monospaced())
                                        .foregroundStyle(unbezelCobalt)
                                }
                            }
                            if let wanErr = member.wanError, !wanErr.isEmpty {
                                Text(wanErr)
                                    .font(.caption2)
                                    .foregroundStyle(UnbezelPalette.warn)
                            }
                        }
                        .padding(.vertical, 2)
                    }
                }
            }

            Section("运行日志") {
                ForEach(store.logs) { entry in
                    VStack(alignment: .leading, spacing: 3) {
                        HStack(spacing: 6) {
                            Text(entry.timestamp)
                                .font(.caption2.monospaced())
                                .foregroundStyle(.secondary)
                            Text(entry.level.uppercased())
                                .font(.caption2.weight(.bold))
                                .foregroundStyle(colorForLevel(entry.level))
                        }
                        Text(entry.message)
                            .font(.caption)
                            .textSelection(.enabled)
                    }
                    .padding(.vertical, 2)
                }
            }
        }
        .navigationTitle("网络与日志")
        .toolbar(.hidden, for: .tabBar)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Button(copied ? "已复制" : "复制日志") {
                    PasteboardCoordinator.shared.writeLocal(text: store.exportLogsText(), sensitive: false)
                    copied = true
                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                        copied = false
                    }
                }
            }
        }
    }

    private func pathSummary(for member: PersonalMemberUi) -> String {
        if !member.connectionPathLabel.isEmpty {
            return member.connectionPathLabel
        }
        if !member.connectionPath.isEmpty {
            return member.connectionPath
        }
        return member.wanReachable ? "跨网待机（按需接通）" : member.statusText
    }

    private func colorForLevel(_ level: String) -> Color {
        switch level {
        case "ok": return .green
        case "warn": return .orange
        case "error": return .red
        default: return unbezelCobalt
        }
    }
}

// MARK: - iOS Update Prompt Sheet

private struct UpdatePromptSheet: View {
    @EnvironmentObject private var store: UnbezelStore
    @Environment(\.dismiss) private var dismiss
    let release: AppReleaseInfo

    var body: some View {
        NavigationStack {
            VStack(alignment: .leading, spacing: 16) {
                HStack(spacing: 12) {
                    Image(systemName: "arrow.down.app.fill")
                        .font(.system(size: 32))
                        .foregroundStyle(unbezelCobalt)
                        .frame(width: 48, height: 48)
                        .background(unbezelCobalt.opacity(0.12))
                        .clipShape(RoundedRectangle(cornerRadius: 12))
                    VStack(alignment: .leading, spacing: 2) {
                        Text("发现新版本 v\(release.version)")
                            .font(.headline)
                        Text("当前版本 v\(store.currentAppVersion)（Build \(store.currentBuildNumber)）")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                }

                ScrollView {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("更新内容")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                        Text(release.notes.isEmpty ? "包含稳定性改进与功能更新。" : release.notes)
                            .font(.subheadline)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .padding(12)
                    .background(UnbezelPalette.muted)
                    .clipShape(RoundedRectangle(cornerRadius: 12))
                }

                Text("iOS 版本通过 Apple TestFlight 分发。点击下方按钮将打开 TestFlight，请在其中点击「更新」安装最新版本。")
                    .font(.caption)
                    .foregroundStyle(.secondary)

                VStack(spacing: 10) {
                    Button {
                        store.openTestFlightForUpdate()
                    } label: {
                        Label("前往 TestFlight 更新", systemImage: "arrow.up.forward.app.fill")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.large)

                    HStack(spacing: 12) {
                        Button("跳过此版本") {
                            store.skipUpdate(version: release.version)
                        }
                        .buttonStyle(.bordered)
                        .frame(maxWidth: .infinity)

                        Button("查看发布说明") {
                            store.openGitHubReleases()
                        }
                        .buttonStyle(.bordered)
                        .frame(maxWidth: .infinity)
                    }
                    .controlSize(.regular)
                }
            }
            .padding()
            .navigationTitle("应用更新")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("稍后") {
                        dismiss()
                    }
                }
            }
        }
    }
}

private struct SmsOtpSetupSheet: View {
    @EnvironmentObject private var store: UnbezelStore
    @Environment(\.dismiss) private var dismiss

    private struct KeywordPreset: Identifiable {
        let id: String
        let keyword: String
        let tag: String
    }

    private static let presets: [KeywordPreset] = [
        KeywordPreset(id: "zh-otp", keyword: "验证码", tag: "推荐"),
        KeywordPreset(id: "en-code", keyword: "code", tag: "英文"),
        KeywordPreset(id: "zh-verify", keyword: "校验码", tag: "金融"),
        KeywordPreset(id: "zh-dynamic", keyword: "动态码", tag: "银行"),
    ]
    private static let shortcutsAppStoreURL = URL(string: "https://apps.apple.com/app/id1462947752")!

    @State private var selectedKeyword: String = "验证码"
    @State private var showManualFallback = false
    @State private var jumpNotice: String?
    @State private var jumpError: String?
    @State private var isTesting = false
    @State private var testFeedback: (ok: Bool, message: String)?

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    introHeader
                    templateStepsCard
                    selfTestCard
                    manualFallbackCard
                }
                .padding()
            }
            .background(UnbezelPalette.page)
            .navigationTitle("快速配置短信同步")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("完成") {
                        dismiss()
                    }
                }
            }
            .safeAreaInset(edge: .bottom) {
                bottomActionBar
            }
        }
        .tint(unbezelCobalt)
    }

    private var introHeader: some View {
        HStack(alignment: .top, spacing: 12) {
            Image(systemName: "key.radiowaves.forward")
                .font(.title3.weight(.semibold))
                .foregroundStyle(unbezelCobalt)
                .frame(width: 40, height: 40)
                .background(unbezelCobalt.opacity(0.12), in: RoundedRectangle(cornerRadius: 10))
            VStack(alignment: .leading, spacing: 3) {
                Text("2 步完成配置")
                    .font(.subheadline.weight(.semibold))
                Text("一键导入官方模板「Unbezel 同步短信验证码」，再打开卡片里的「自动化」开关即可生效。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .unbezelCard()
    }

    private var templateStepsCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("推荐方式：使用官方模板")
                .font(.subheadline.weight(.semibold))

            stepRow(
                number: 1,
                title: "一键添加「Unbezel 同步短信验证码」",
                detail: "点击底部蓝色按钮，在系统弹出的快捷指令页面中点「添加快捷指令」。"
            )
            Divider()
            stepRow(
                number: 2,
                title: "打开卡片里的「自动化」开关",
                detail: "系统安全策略会让导入后的模板默认处于「自动化已关闭」。点下方按钮直接打开该快捷指令编辑页，把第一张卡片底部的「自动化」开关打开即可。"
            )

            Button {
                jumpError = nil
                Task {
                    let opened = await store.openSmsOtpShortcutEditor()
                    if opened {
                        jumpNotice = "已打开「Unbezel 同步短信验证码」，把第一张卡片里的「自动化」开关打开即可。"
                    } else {
                        jumpNotice = nil
                        jumpError = "未检测到系统「快捷指令」App，请先在 App Store 恢复安装。"
                    }
                }
            } label: {
                Label("打开模板并开启「自动化」开关", systemImage: "switch.2")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.bordered)
            .controlSize(.regular)
        }
        .unbezelCard()
    }

    private func stepRow(number: Int, title: String, detail: String) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Text("\(number)")
                .font(.caption.weight(.bold).monospacedDigit())
                .foregroundStyle(.white)
                .frame(width: 22, height: 22)
                .background(unbezelCobalt, in: Circle())
            VStack(alignment: .leading, spacing: 3) {
                Text(title)
                    .font(.subheadline.weight(.semibold))
                Text(detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var selfTestCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text("验证同步链路")
                    .font(.subheadline.weight(.semibold))
                Spacer()
                HStack(spacing: 5) {
                    Circle()
                        .fill(store.canShare ? Color.green : Color.secondary)
                        .frame(width: 7, height: 7)
                    Text(store.canShare ? "\(store.snapshot.personal.onlineTargets.count) 台个人设备在线" : "暂无在线设备")
                        .font(.caption)
                        .foregroundStyle(store.canShare ? .primary : .secondary)
                }
            }

            Text("无需等待真实短信，可立即发送一条模拟验证码到在线电脑，按 ⌘V / Ctrl+V 验证是否同步成功。")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            Button {
                guard !isTesting else { return }
                isTesting = true
                testFeedback = nil
                Task {
                    let result = await store.sendTestOtp()
                    isTesting = false
                    testFeedback = (result.ok, result.message)
                }
            } label: {
                HStack(spacing: 8) {
                    if isTesting {
                        ProgressView()
                            .controlSize(.small)
                        Text("正在发送测试验证码…")
                    } else {
                        Label("发送测试验证码到在线设备", systemImage: "paperplane.fill")
                    }
                }
                .frame(maxWidth: .infinity)
            }
            .buttonStyle(.bordered)
            .controlSize(.regular)
            .disabled(isTesting)

            if let feedback = testFeedback {
                HStack(alignment: .top, spacing: 6) {
                    Image(systemName: feedback.ok ? "checkmark.circle.fill" : "exclamationmark.triangle.fill")
                        .foregroundStyle(feedback.ok ? Color.green : Color.orange)
                        .font(.caption)
                        .padding(.top, 1)
                    Text(feedback.message)
                        .font(.caption)
                        .foregroundStyle(feedback.ok ? Color.primary : Color.orange)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(
                    (feedback.ok ? Color.green.opacity(0.08) : Color.orange.opacity(0.1)),
                    in: RoundedRectangle(cornerRadius: 10)
                )
            }

            if !store.lastOtpSyncSummary.isEmpty {
                Text(store.lastOtpSyncSummary)
                    .font(.caption)
                    .foregroundStyle(unbezelCobalt)
            }
        }
        .unbezelCard()
    }

    private var manualFallbackCard: some View {
        DisclosureGroup("旧版 iOS 或需要手动配置其他关键词", isExpanded: $showManualFallback) {
            VStack(alignment: .leading, spacing: 10) {
                Text("如果当前 iOS 版本导入模板后未自动带出触发条件，或需要额外监听英文短信，可按下面方式手动新建：")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.top, 6)

                LazyVGrid(columns: [GridItem(.adaptive(minimum: 80), spacing: 8)], spacing: 8) {
                    ForEach(Self.presets) { preset in
                        let isSelected = selectedKeyword == preset.keyword
                        Button {
                            selectedKeyword = preset.keyword
                        } label: {
                            HStack(spacing: 4) {
                                Text(preset.keyword)
                                    .font(.caption.weight(.semibold))
                                Text(preset.tag)
                                    .font(.caption2)
                                    .foregroundStyle(isSelected ? Color.white.opacity(0.85) : Color.secondary)
                            }
                            .frame(maxWidth: .infinity, minHeight: 32)
                            .padding(.horizontal, 6)
                            .background(
                                isSelected ? unbezelCobalt : UnbezelPalette.muted,
                                in: RoundedRectangle(cornerRadius: 8)
                            )
                            .foregroundStyle(isSelected ? Color.white : Color.primary)
                        }
                        .buttonStyle(.plain)
                    }
                }

                VStack(alignment: .leading, spacing: 5) {
                    Text("1. 点下方按钮直达「新建自动化」，选择「信息」")
                    Text("2. 点「信息包含」粘贴「\(selectedKeyword)」，勾选「立即运行」→「下一步」")
                    Text("3. 选择已导入的「Unbezel 同步短信验证码」，或「新建空白自动化」添加「同步短信验证码」并传入「快捷指令输入」")
                }
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

                Button {
                    jumpError = nil
                    store.copyLocalOnly(selectedKeyword)
                    jumpNotice = "已复制「\(selectedKeyword)」（仅本机生效，不会覆盖电脑剪贴板）"
                    Task {
                        let opened = await store.openShortcutsCreateAutomation()
                        if !opened {
                            jumpNotice = nil
                            jumpError = "未检测到系统「快捷指令」App，请先在 App Store 恢复安装。"
                        }
                    }
                } label: {
                    Label("复制「\(selectedKeyword)」并前往新建自动化", systemImage: "arrow.up.forward.app")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
            }
        }
        .font(.subheadline.weight(.semibold))
        .unbezelCard()
    }

    private var bottomActionBar: some View {
        VStack(spacing: 8) {
            if let jumpError {
                VStack(spacing: 6) {
                    Text(jumpError)
                        .font(.caption)
                        .foregroundStyle(.orange)
                        .multilineTextAlignment(.center)
                    Button("前往 App Store 安装「快捷指令」") {
                        UIApplication.shared.open(Self.shortcutsAppStoreURL)
                    }
                    .font(.caption.weight(.semibold))
                }
            } else if let jumpNotice {
                Text(jumpNotice)
                    .font(.caption)
                    .foregroundStyle(unbezelCobalt)
                    .multilineTextAlignment(.center)
            }

            Button {
                jumpError = nil
                Task {
                    let opened = await store.openSmsOtpShortcutTemplate()
                    if opened {
                        jumpNotice = "已跳转导入模板；添加完成后，回到这里点第 2 步直达编辑页把「自动化」开关打开。"
                    } else {
                        jumpNotice = nil
                        jumpError = "无法打开快捷指令模板，请确认系统已安装「快捷指令」并保持网络连接。"
                    }
                }
            } label: {
                Label("一键添加快捷指令模板", systemImage: "arrow.down.app.fill")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .controlSize(.large)
        }
        .padding(.horizontal)
        .padding(.top, 10)
        .padding(.bottom, 12)
        .background(.ultraThinMaterial)
        .overlay(alignment: .top) { Divider() }
    }
}

private struct DesktopClipboardSetupSheet: View {
    @EnvironmentObject private var store: UnbezelStore
    @Environment(\.dismiss) private var dismiss

    private static let shortcutsAppStoreURL = URL(string: "https://apps.apple.com/app/id1462947752")!

    @State private var isTesting = false
    @State private var testResult: UnbezelStore.DesktopClipboardTestResult?
    @State private var jumpNotice: String?
    @State private var jumpError: String?

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    introHeader
                    automationStepsCard
                    fallbackTipsCard
                    selfTestCard
                }
                .padding()
            }
            .background(UnbezelPalette.page)
            .navigationTitle("电脑截图快捷指令")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button("完成") {
                        dismiss()
                    }
                }
            }
            .safeAreaInset(edge: .bottom) {
                bottomActionBar
            }
        }
        .tint(unbezelCobalt)
    }

    private var introHeader: some View {
        HStack(alignment: .top, spacing: 12) {
            Image(systemName: "doc.on.clipboard")
                .font(.title3.weight(.semibold))
                .foregroundStyle(unbezelCobalt)
                .frame(width: 40, height: 40)
                .background(unbezelCobalt.opacity(0.12), in: RoundedRectangle(cornerRadius: 10))
            VStack(alignment: .leading, spacing: 3) {
                Text("电脑截图 · 微信/飞书直接粘贴")
                    .font(.subheadline.weight(.semibold))
                Text("利用系统快捷指令进程写入本机剪贴板，不切出微信或飞书即可将电脑刚截的图拉到手机粘贴发送。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .unbezelCard()
    }

    private var automationStepsCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("推荐方式：打开微信 / 飞书时自动同步")
                .font(.subheadline.weight(.semibold))

            stepRow(
                number: 1,
                title: "新建「特定 App」自动化",
                detail: "点底部按钮打开「快捷指令 → 自动化 → + → 特定 App」，勾选「微信」「飞书」，选择「已打开」并设为「立即运行」，关闭「运行时通知」。"
            )
            Divider()
            stepRow(
                number: 2,
                title: "串联「获取电脑剪贴板」与「拷贝到剪贴板」",
                detail: "依次添加 3 个动作：\n① Unbezel「获取电脑剪贴板」（保持「仅获取新内容」开启）\n② 「如果 [电脑剪贴板] 有任何值」\n③ 在「如果」内添加「拷贝到剪贴板」，展开并开启「仅本机」。"
            )
            Divider()
            stepRow(
                number: 3,
                title: "关闭粘贴确认弹窗（可选）",
                detail: "前往 iOS「设置 → 微信 / 飞书 → 从其他 App 粘贴」改为「允许」。之后在电脑截图、打开手机微信/飞书，直接点输入框「粘贴」即可发送。"
            )
        }
        .unbezelCard()
    }

    private var fallbackTipsCard: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("停留在聊天窗口内时怎么拉取？")
                .font(.subheadline.weight(.semibold))
            Text("若手机一直停留在微信或飞书界面未切走，可新建一条手动快捷指令（将「仅获取新内容」关闭），绑定到侧边「操作按钮」、控制中心按钮或「辅助功能 → 轻点背面」，按一下即可在当前页面静默拉取最新电脑截图。")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .unbezelCard()
    }

    private var selfTestCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text("验证拉取链路")
                    .font(.subheadline.weight(.semibold))
                Spacer()
                HStack(spacing: 5) {
                    Circle()
                        .fill(store.canShare ? Color.green : Color.secondary)
                        .frame(width: 7, height: 7)
                    Text(store.canShare ? "\(store.snapshot.personal.onlineTargets.count) 台个人设备在线" : "暂无在线设备")
                        .font(.caption)
                        .foregroundStyle(store.canShare ? .primary : .secondary)
                }
            }

            Text("先在电脑上用飞书、微信或系统截一张图，再点下方按钮立即拉取并写入本机剪贴板。")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            Button {
                guard !isTesting else { return }
                isTesting = true
                testResult = nil
                Task {
                    let result = await store.testFetchDesktopClipboard(preferImageOnly: false)
                    testResult = result
                    isTesting = false
                }
            } label: {
                HStack(spacing: 8) {
                    if isTesting {
                        ProgressView()
                            .controlSize(.small)
                    } else {
                        Image(systemName: "arrow.down.doc")
                    }
                    Text(isTesting ? "正在拉取电脑剪贴板…" : "立即测试拉取电脑剪贴板")
                }
                .frame(maxWidth: .infinity)
            }
            .buttonStyle(.bordered)
            .disabled(isTesting)

            if let result = testResult {
                VStack(alignment: .leading, spacing: 8) {
                    HStack(alignment: .top, spacing: 8) {
                        Image(systemName: result.ok ? "checkmark.circle.fill" : "exclamationmark.triangle.fill")
                            .foregroundStyle(result.ok ? Color.green : Color.orange)
                        Text(result.message)
                            .font(.caption)
                            .foregroundStyle(.primary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    if let img = result.previewImage {
                        Image(uiImage: img)
                            .resizable()
                            .scaledToFit()
                            .frame(maxWidth: .infinity, maxHeight: 160)
                            .clipShape(RoundedRectangle(cornerRadius: 8))
                            .overlay(
                                RoundedRectangle(cornerRadius: 8)
                                    .stroke(UnbezelPalette.border, lineWidth: 1)
                            )
                    }
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(
                    (result.ok ? Color.green : Color.orange).opacity(0.08),
                    in: RoundedRectangle(cornerRadius: 10)
                )
            }
        }
        .unbezelCard()
    }

    private func stepRow(number: Int, title: String, detail: String) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Text("\(number)")
                .font(.caption.weight(.bold).monospacedDigit())
                .foregroundStyle(.white)
                .frame(width: 22, height: 22)
                .background(unbezelCobalt, in: Circle())
            VStack(alignment: .leading, spacing: 3) {
                Text(title)
                    .font(.subheadline.weight(.semibold))
                Text(detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var bottomActionBar: some View {
        VStack(spacing: 8) {
            if let jumpError {
                VStack(spacing: 6) {
                    Text(jumpError)
                        .font(.caption)
                        .foregroundStyle(.orange)
                        .multilineTextAlignment(.center)
                    Button("前往 App Store 安装「快捷指令」") {
                        UIApplication.shared.open(Self.shortcutsAppStoreURL)
                    }
                    .font(.caption.weight(.semibold))
                }
            } else if let jumpNotice {
                Text(jumpNotice)
                    .font(.caption)
                    .foregroundStyle(unbezelCobalt)
                    .multilineTextAlignment(.center)
            }

            Button {
                jumpError = nil
                Task {
                    let opened = await store.openShortcutsCreateAutomation()
                    if opened {
                        jumpNotice = "已打开「快捷指令」，按上方 3 步创建「特定 App」自动化即可。"
                    } else {
                        jumpNotice = nil
                        jumpError = "未检测到系统「快捷指令」App，请先在 App Store 恢复安装。"
                    }
                }
            } label: {
                Label("打开快捷指令创建自动化", systemImage: "arrow.up.forward.app.fill")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .controlSize(.large)
        }
        .padding(.horizontal)
        .padding(.top, 10)
        .padding(.bottom, 12)
        .background(.ultraThinMaterial)
        .overlay(alignment: .top) { Divider() }
    }
}
