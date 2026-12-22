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

struct SettingsView: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var showSmsOtpSetup = false
    @State private var shortcutsLaunchError: String?

    var body: some View {
        ScrollView {
            VStack(spacing: 12) {
                capabilitiesCard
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
                    Label("运行日志", systemImage: "terminal").unbezelCard()
                }
            }
            .padding(14)
            .frame(maxWidth: 720)
            .frame(maxWidth: .infinity)
        }
        .background(UnbezelPalette.page)
        .navigationTitle("设置")
        .toolbar(.hidden, for: .tabBar)
        .sheet(isPresented: $showSmsOtpSetup) {
            SmsOtpSetupSheet()
                .environmentObject(store)
                .presentationDetents([.large])
        }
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

// MARK: - Logs

private struct LogsView: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var copied = false

    var body: some View {
        List(store.logs) { entry in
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
        .navigationTitle("运行日志")
        .toolbar(.hidden, for: .tabBar)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Button(copied ? "已复制" : "复制日志") {
                    UIPasteboard.general.string = store.exportLogsText()
                    copied = true
                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                        copied = false
                    }
                }
            }
        }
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
