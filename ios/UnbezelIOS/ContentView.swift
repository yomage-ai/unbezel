import SwiftUI
import PhotosUI
import Photos
import ImageIO
import UniformTypeIdentifiers

private let unbezelCobalt = Color(red: 40.0 / 255.0, green: 78.0 / 255.0, blue: 245.0 / 255.0)

struct ContentView: View {
    @EnvironmentObject private var store: UnbezelStore
    @Environment(\.horizontalSizeClass) private var sizeClass
    @State private var selectedSection: AppSection = .connect

    enum AppSection: String, CaseIterable, Identifiable {
        case connect = "连接"
        case table = "共享茶几"
        case workspace = "剪贴板与文件"
        case remote = "设备画面"

        var id: String { rawValue }

        var icon: String {
            switch self {
            case .connect: return "link.circle.fill"
            case .table: return "cup.and.saucer.fill"
            case .workspace: return "doc.on.clipboard.fill"
            case .remote: return "display"
            }
        }
    }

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
                // iPhone compact TabView layout
                TabView(selection: $selectedSection) {
                    ForEach(AppSection.allCases) { section in
                        NavigationStack {
                            detailView(for: section)
                        }
                        .tabItem {
                            Label(section.rawValue, systemImage: section.icon)
                        }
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
            if token != nil { selectedSection = .connect }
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

    @ViewBuilder
    private func detailView(for section: AppSection) -> some View {
        switch section {
        case .connect:
            ConnectTabView()
        case .table:
            CoffeeTableView()
        case .workspace:
            WorkspaceTabView()
        case .remote:
            RemotePreviewTabView()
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

// MARK: - Tab 1: Connect & Discovery

private struct DeviceTargetPicker: View {
    let label: String
    let selectedRoute: String?
    let selectedLabel: String
    let onlineTargets: [TargetOptionUi]
    let onSelect: (String) -> Void

    var body: some View {
        Menu {
            ForEach(onlineTargets) { device in
                Button {
                    onSelect(device.route)
                } label: {
                    if device.route == selectedRoute { Label(device.label, systemImage: "checkmark") }
                    else { Text(device.label) }
                }
            }
        } label: {
            HStack {
                Text(label).foregroundStyle(.primary)
                Spacer()
                Text(selectedLabel)
                    .lineLimit(2).multilineTextAlignment(.trailing)
                Image(systemName: "chevron.up.chevron.down").font(.caption)
            }
            .font(.subheadline)
            .frame(minHeight: 44)
            .contentShape(Rectangle())
        }
        .disabled(onlineTargets.isEmpty)
    }
}

private struct PersonalDevicesCard: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var updatePlan: UpdatePlanUi?
    @State private var remove: PersonalMemberUi?
    @State private var leaving = false
    private var personal: PersonalUiSnapshot { store.snapshot.personal }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Label("我的设备", systemImage: "laptopcomputer.and.iphone").font(.headline)
                Spacer()
                if personal.joined { Text(personal.deviceCountText).font(.caption).foregroundStyle(.secondary) }
            }
            if personal.joined, let plan = personal.updates {
                Button { updatePlan = plan } label: {
                    HStack {
                        Text(plan.summary)
                        Spacer()
                        Image(systemName: "chevron.right")
                    }.font(.subheadline).frame(minHeight: 44).contentShape(Rectangle())
                }
                .sheet(item: $updatePlan) { selection in
                    NavigationStack {
                        ScrollView {
                            Text(selection.details).frame(maxWidth: .infinity, alignment: .leading).padding()
                        }
                        .navigationTitle("设备更新")
                        .navigationBarTitleDisplayMode(.inline)
                        .toolbar {
                            ToolbarItem(placement: .cancellationAction) {
                                Button("关闭") { updatePlan = nil }
                            }
                        }
                        .safeAreaInset(edge: .bottom) {
                            if !selection.targets.isEmpty {
                                Button("更新 \(selection.targets.count) 台设备") {
                                    store.installUpdates(selection)
                                    updatePlan = nil
                                }.buttonStyle(.borderedProminent).padding()
                            }
                        }
                    }.presentationDetents([.medium, .large])
                }
            }
            Text("本机配对码  \(store.fingerprint)").font(.subheadline.monospacedDigit()).textSelection(.enabled)
            if personal.blocked {
                Text("名册未能保存，已暂停连接。").foregroundStyle(.orange)
                Button("重新保存") { store.dispatchAction("retry_space") }
            } else if let invitation = personal.pending {
                Divider()
                Text("「\(invitation.name)」请求加入我的设备").font(.subheadline.bold())
                Text("对方配对码  \(invitation.code)").monospacedDigit()
                Text("请核对两端配对码。加入后将同步剪贴板，可互传文件并使用设备支持的画面和键鼠功能。请仅添加自己的设备。")
                    .font(.caption).foregroundStyle(.secondary)
                HStack {
                    Button("拒绝", role: .cancel) {
                        store.dispatchAction("respond_pair", ["token": invitation.token, "accept": false])
                    }
                    .buttonStyle(.bordered)
                    Button("加入我的设备") {
                        store.dispatchAction("respond_pair", ["token": invitation.token, "accept": true])
                    }
                    .buttonStyle(.borderedProminent)
                }
            } else if personal.pairing {
                HStack { ProgressView(); Text("等待另一台设备确认…").font(.subheadline) }
            } else if !personal.joined {
                Text("在同一局域网打开 Unbezel，从附近设备中选择自己的设备。")
                    .font(.subheadline).foregroundStyle(.secondary)
            }
            ForEach(personal.members) { member in
                Divider()
                HStack(spacing: 12) {
                    Image(systemName: iconForPlatformKind(member.platformKind)).foregroundStyle(unbezelCobalt)
                    VStack(alignment: .leading, spacing: 3) {
                        Text(member.displayName).lineLimit(2).font(.subheadline.weight(.semibold))
                        Text("\(member.statusText) · \(member.code)").font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Menu {
                        Button(member.paused ? "恢复连接" : "暂停连接") {
                            store.dispatchAction("pause_member", ["fingerprint": member.id, "paused": !member.paused])
                        }
                        Button("移除设备", role: .destructive) { remove = member }
                    } label: {
                        Image(systemName: "ellipsis.circle").frame(width: 44, height: 44)
                    }.accessibilityLabel("管理" + member.displayName)
                }
            }
            if personal.remaining > 0 {
                Text("还有 \(personal.remaining) 台设备待同步").font(.caption).foregroundStyle(.secondary)
            }
            if !personal.message.isEmpty { Text(personal.message).font(.caption).foregroundStyle(.secondary) }
            if personal.joined {
                Button("本机退出个人空间", role: .destructive) { leaving = true }.font(.subheadline)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding()
        .background(Color(.systemBackground), in: RoundedRectangle(cornerRadius: 16))
        .alert("移除「\(remove?.displayName ?? "")」？", isPresented: Binding(get: { remove != nil }, set: { if !$0 { remove = nil } }), presenting: remove) { member in
            Button("移除", role: .destructive) { store.dispatchAction("remove_member", ["fingerprint": member.id]) }
            Button("取消", role: .cancel) {}
        } message: { _ in Text(personal.removeMemberWarning) }
        .alert("本机退出个人空间？", isPresented: $leaving) {
            Button("退出", role: .destructive) { store.dispatchAction("leave_space") }
            Button("取消", role: .cancel) {}
        } message: { Text(personal.leaveSpaceWarning) }
    }
}

private struct ConnectTabView: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var pairing: NearbyPeerUi?
    @State private var showSmsOtpSetup = false
    @State private var shortcutsLaunchError: String?

    var body: some View {
        ScrollView {
            VStack(spacing: 16) {
                PersonalDevicesCard()
                discoveredPeersCard
            }
            .padding()
        }
        .background(Color(.systemGroupedBackground))
        .navigationTitle("Unbezel")
        .alert("加入我的设备？", isPresented: Binding(get: { pairing != nil }, set: { if !$0 { pairing = nil } }), presenting: pairing) { device in
            Button("加入我的设备") {
                store.dispatchAction("pair_peer", ["id": device.id, "code": device.fingerprint, "addr": device.addr])
            }
            Button("取消", role: .cancel) {}
        } message: { device in
            Text("请在「\(device.displayName)」上核对配对码 \(device.fingerprint)。加入后将同步剪贴板，可互传文件并使用受支持的画面和键鼠功能。请仅添加自己的设备。")
        }
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                NavigationLink {
                    ScrollView {
                        VStack(spacing: 16) {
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
                            .padding()
                            .background(Color(.systemBackground), in: RoundedRectangle(cornerRadius: 16))
                            NavigationLink {
                                LogsTabView()
                            } label: {
                                Label("运行日志", systemImage: "terminal")
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                    .padding()
                                    .background(Color(.systemBackground), in: RoundedRectangle(cornerRadius: 16))
                            }
                        }
                        .padding()
                    }
                    .background(Color(.systemGroupedBackground))
                    .navigationTitle("设置")
                    .sheet(isPresented: $showSmsOtpSetup) {
                        SmsOtpSetupSheet()
                            .environmentObject(store)
                            .presentationDetents([.large])
                    }
                } label: {
                    Image(systemName: "gearshape")
                        .overlay(alignment: .topTrailing) {
                            if store.hasUpdateNotice {
                                Circle().fill(unbezelCobalt).frame(width: 8, height: 8).offset(x: 3, y: -2)
                            }
                        }
                }
                .accessibilityLabel("设置")
                .accessibilityValue(store.hasUpdateNotice ? "有新版本" : "")
            }
        }
    }

    private var discoveredPeersCard: some View {
        let peers = store.snapshot.nearbyPeers
        return VStack(alignment: .leading, spacing: 12) {
            HStack {
                Label("附近设备", systemImage: "dot.radiowaves.left.and.right").font(.headline)
                Spacer()
                Button("重新扫描") { store.refreshDiscovery() }.font(.caption.weight(.medium))
            }
            if peers.isEmpty {
                HStack(spacing: 10) {
                    ProgressView()
                    VStack(alignment: .leading, spacing: 2) {
                        Text("正在查找附近设备…")
                            .font(.subheadline)
                        Text("请在另一台设备上打开 Unbezel，并连接同一网络")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                .padding(.vertical, 8)
            } else {
                ForEach(peers) { discovered in
                    HStack(spacing: 12) {
                        Image(systemName: iconForPlatformKind(discovered.platformKind))
                            .font(.title3)
                            .foregroundStyle(unbezelCobalt)
                            .frame(width: 36, height: 36)
                            .background(unbezelCobalt.opacity(0.1))
                            .clipShape(RoundedRectangle(cornerRadius: 8))
                        VStack(alignment: .leading, spacing: 2) {
                            Text(discovered.displayName)
                                .font(.subheadline.weight(.semibold))
                                .lineLimit(2)
                            Text(discovered.subtitle)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        Button("加入我的设备") { pairing = discovered }
                            .font(.subheadline).buttonStyle(.borderedProminent)
                            .disabled(!discovered.canPair)
                    }
                    .padding(10)
                    .background(Color(.secondarySystemGroupedBackground))
                    .clipShape(RoundedRectangle(cornerRadius: 12))
                }
            }
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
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
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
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
                        (store.lastOtpSyncSummary.isEmpty ? Color(.secondarySystemGroupedBackground) : Color.green.opacity(0.12)),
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
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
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
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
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

private func iconForPlatformKind(_ kind: String) -> String {
    switch kind {
    case "windows": return "desktopcomputer"
    case "mac": return "laptopcomputer"
    case "mobile": return "iphone"
    default: return "server.rack"
    }
}

// MARK: - Tab 2: Clipboard & Spatial Shelf

private struct WorkspaceTabView: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var showFileImporter = false
    @State private var fileRecipient: String?
    @State private var recipientChanged = false

    private var clip: ClipboardUiSnapshot { store.snapshot.clipboard }
    private var files: FilesUiSnapshot { store.snapshot.files }

    var body: some View {
        ScrollView {
            VStack(spacing: 16) {
                clipboardCard
                shelfSendCard
                if !files.parkedItems.isEmpty {
                    parkedShelfCard
                }
                receivedFilesCard
            }
            .padding()
        }
        .background(Color(.systemGroupedBackground))
        .navigationTitle("剪贴板与文件")
        .fileImporter(
            isPresented: $showFileImporter,
            allowedContentTypes: [.item],
            allowsMultipleSelection: false
        ) { result in
            switch result {
            case .success(let urls):
                if let first = urls.first {
                    guard let fileRecipient, store.snapshot.files.fileTarget == fileRecipient else {
                        recipientChanged = true
                        return
                    }
                    store.sendPickedFile(url: first, expectedTarget: fileRecipient)
                }
            case .failure(let error):
                store.appendLog(level: "error", message: "选择文件失败: \(error.localizedDescription)")
            }
        }
        .alert("接收设备已变更，文件未发送", isPresented: $recipientChanged) {
            Button("好", role: .cancel) {}
        }
    }

    private var clipboardCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            Label("剪贴板", systemImage: "doc.on.clipboard")
                .font(.headline)

            Text(clip.statusText)
                .font(.caption)
                .foregroundStyle(.secondary)

            HStack(spacing: 10) {
                Button {
                    store.pushLocalClipboard()
                } label: {
                    Label("共享到设备", systemImage: "arrow.up.doc")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .disabled(!clip.canShare)

                Button {
                    store.pullRemoteClipboard()
                } label: {
                    Label("复制到本机", systemImage: "arrow.down.doc")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .disabled(!clip.canPullText)
            }

            if !clip.lastRemoteText.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text("最近同步内容")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.secondary)
                    Text(clip.lastRemoteText)
                        .font(.callout)
                        .lineLimit(4)
                        .textSelection(.enabled)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(10)
                .background(Color(.secondarySystemGroupedBackground))
                .clipShape(RoundedRectangle(cornerRadius: 10))
            }
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
    }

    private var shelfSendCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            Label("发文件", systemImage: "tray.and.arrow.up.fill")
                .font(.headline)

            DeviceTargetPicker(
                label: "接收设备",
                selectedRoute: files.fileTarget,
                selectedLabel: files.fileTargetLabel,
                onlineTargets: store.snapshot.personal.onlineTargets,
                onSelect: { store.selectFileTarget($0) }
            )
            if !store.snapshot.personal.message.isEmpty {
                Text(store.snapshot.personal.message).font(.caption).foregroundStyle(.secondary)
            }

            Button {
                fileRecipient = files.fileTarget
                showFileImporter = true
            } label: {
                Label("选择文件", systemImage: "plus.circle.fill")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .disabled(!files.canSendFile)
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
    }

    private var parkedShelfCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            Label("待接收文件", systemImage: "tray.full.fill")
                .font(.headline)

            ForEach(files.parkedItems) { item in
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(item.summary)
                            .font(.subheadline.weight(.semibold))
                        Text(item.subtitle)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button(item.actionLabel) {
                        if item.expired {
                            store.dispatchAction("dismiss_shelf", ["payload_id": item.payloadId])
                        } else {
                            store.takeShelfItem(item)
                        }
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(!item.canAct)
                }
                .padding(10)
                .background(Color(.secondarySystemGroupedBackground))
                .clipShape(RoundedRectangle(cornerRadius: 12))
            }
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
    }

    private var receivedFilesCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            Label("已接收文件", systemImage: "folder.fill")
                .font(.headline)

            if files.receivedFiles.isEmpty {
                Text("暂无已接收文件")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 6)
            } else {
                Text("在「文件」中打开本机的 Unbezel → UnbezelInbox 文件夹。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                ForEach(files.receivedFiles) { file in
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(file.name)
                                .font(.subheadline.weight(.medium))
                                .lineLimit(1)
                            Text(file.sizeText)
                                .font(.caption2.monospaced())
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        ShareLink(item: file.fileURL) {
                            Image(systemName: "square.and.arrow.up")
                        }
                        .buttonStyle(.bordered)
                    }
                    .padding(10)
                    .background(Color(.secondarySystemGroupedBackground))
                    .clipShape(RoundedRectangle(cornerRadius: 12))
                }
            }
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
    }
}

// MARK: - Tab 3: Remote Desktop Preview & Touch Control

private struct RemotePreviewTabView: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var rightClickMode = false
    @State private var gestureOriginRoute: String?
    @State private var gestureOriginFrameSeq: UInt64 = 0
    private var remote: RemoteUiSnapshot { store.snapshot.remote }

    var body: some View {
        ScrollView {
            VStack(spacing: 16) {
                controlHeaderCard
                screenshotSurfaceCard
                if !remote.viewOnly { remoteKeyboardAndScrollCard }
            }
            .padding()
        }
        .background(Color(.systemGroupedBackground))
        .navigationTitle("设备画面")
    }

    private var controlHeaderCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            DeviceTargetPicker(
                label: "查看设备",
                selectedRoute: remote.viewTarget,
                selectedLabel: remote.viewTargetLabel,
                onlineTargets: store.snapshot.personal.onlineTargets,
                onSelect: { store.selectViewTarget($0) }
            )
            HStack(spacing: 12) {
                Text(remote.accessHint)
                    .font(.caption).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                Spacer()
                Button {
                    store.refreshRemoteScreenshot()
                } label: {
                    if remote.isLoading { ProgressView() }
                    else { Label("刷新画面", systemImage: "camera.viewfinder") }
                }
                .buttonStyle(.borderedProminent)
                .disabled(!remote.canPreview || remote.isLoading)
            }
            if !remote.viewOnly {
                Toggle("轻点触发右键点击（关闭为左键）", isOn: $rightClickMode)
                    .font(.caption)
                    .disabled(!store.canInteractWithRemote)
            }
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
    }

    private var screenshotSurfaceCard: some View {
        VStack(spacing: 10) {
            if let err = remote.error {
                Label(err, systemImage: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }

            if let image = store.remoteScreenshot,
               let renderedRoute = store.remoteScreenshotRoute {
                let renderedSeq = store.remoteScreenshotFrameSeq
                let aspect = max(image.size.width / max(image.size.height, 1), 0.4)
                GeometryReader { geo in
                    Image(uiImage: image)
                        .resizable()
                        .scaledToFit()
                        .frame(width: geo.size.width, height: geo.size.height)
                        .contentShape(Rectangle())
                        .gesture(
                            DragGesture(minimumDistance: 0)
                                .onChanged { _ in
                                    if gestureOriginRoute == nil {
                                        gestureOriginRoute = renderedRoute
                                        gestureOriginFrameSeq = renderedSeq
                                    }
                                }
                                .onEnded { value in
                                    defer {
                                        gestureOriginRoute = nil
                                        gestureOriginFrameSeq = 0
                                    }
                                    guard gestureOriginRoute == renderedRoute,
                                          gestureOriginFrameSeq == renderedSeq,
                                          renderedSeq > 0 else { return }
                                    let nx = value.location.x / max(geo.size.width, 1)
                                    let ny = value.location.y / max(geo.size.height, 1)
                                    store.sendRemoteClick(
                                        expectedRoute: renderedRoute,
                                        frameSeq: renderedSeq,
                                        normalizedX: nx,
                                        normalizedY: ny,
                                        button: rightClickMode ? 1 : 0,
                                        count: 1
                                    )
                                }
                        )
                }
                .id("\(renderedRoute)-\(renderedSeq)")
                .aspectRatio(aspect, contentMode: .fit)
                .clipShape(RoundedRectangle(cornerRadius: 12))
                .overlay(
                    RoundedRectangle(cornerRadius: 12)
                        .stroke(Color(.separator), lineWidth: 1)
                )
            } else {
                VStack(spacing: 10) {
                    Image(systemName: "rectangle.dashed.and.paperclip")
                        .font(.largeTitle)
                        .foregroundStyle(.secondary)
                    Text("点击「刷新画面」查看所选设备的屏幕")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity)
                .frame(height: 220)
                .background(Color(.secondarySystemGroupedBackground))
                .clipShape(RoundedRectangle(cornerRadius: 12))
            }
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
    }

    private var remoteKeyboardAndScrollCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            Label("远端滚轮与键盘输入", systemImage: "keyboard")
                .font(.headline)

            HStack(spacing: 10) {
                Button {
                    store.sendRemoteScroll(dx: 0, dy: 5)
                } label: {
                    Label("向上滚动", systemImage: "arrow.up")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .disabled(!store.canInteractWithRemote)

                Button {
                    store.sendRemoteScroll(dx: 0, dy: -5)
                } label: {
                    Label("向下滚动", systemImage: "arrow.down")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .disabled(!store.canInteractWithRemote)
            }

            HStack(spacing: 8) {
                TextField("输入文本发送到目标设备…", text: $store.remoteTypeInput)
                    .textFieldStyle(.roundedBorder)
                    .disabled(!store.canInteractWithRemote)
                Button("发送") {
                    store.sendRemoteText()
                }
                .buttonStyle(.borderedProminent)
                .disabled(!store.canInteractWithRemote || store.remoteTypeInput.isEmpty)
            }
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
    }
}

// MARK: - Tab 4: Logs

private struct LogsTabView: View {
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
                    .background(Color(.secondarySystemGroupedBackground))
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
            .background(Color(.systemGroupedBackground))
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
        .padding()
        .background(Color(.systemBackground), in: RoundedRectangle(cornerRadius: 16))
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
        .padding()
        .background(Color(.systemBackground), in: RoundedRectangle(cornerRadius: 16))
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
        .padding()
        .background(Color(.systemBackground), in: RoundedRectangle(cornerRadius: 16))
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
                                isSelected ? unbezelCobalt : Color(.secondarySystemGroupedBackground),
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
        .padding()
        .background(Color(.systemBackground), in: RoundedRectangle(cornerRadius: 16))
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

// MARK: Shared coffee table
private struct CoffeeTableView: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var creating = false
    @State private var newName = ""
    @State private var removal: TablePartyUi?
    @State private var recall: TableCardUi?
    @State private var spatial = false
    @State private var selecting = false
    @State private var selected: Set<String> = []
    @State private var previewID: String?
    @State private var pickingFile = false
    @State private var pickingPhoto = false
    @State private var showingNote = false
    @State private var note = ""
    @State private var photo: PhotosPickerItem?
    @State private var target = ""
    @State private var zoom: CGFloat = 1
    @GestureState private var pinch: CGFloat = 1

    private var table: CoffeeTableUiSnapshot { store.snapshot.table }
    private var circle: String { table.activeCircleId }
    private var items: [TableCardUi] { table.cards }
    private var parties: [TablePartyUi] { table.members }
    private var manages: Bool { table.manages }
    private var candidates: [InviteCandidateUi] { table.inviteCandidates }

    private func targetNow() { target = circle }
    private func take(_ row: TableCardUi) {
        if !row.text.isEmpty {
            UIPasteboard.general.string = row.text
            store.dispatchAction("table_set_message", ["circle": circle, "message": "已复制便签"])
        } else if row.online && row.fraction == nil {
            store.dispatchAction("table_take_card", ["circle": row.circle, "key": row.key])
        }
    }

    private var tableHeader: some View {
        HStack {
            if table.canSwitchCircle {
                Menu {
                    ForEach(table.circles) { pair in
                        Button(pair.title) {
                            store.dispatchAction("table_select_circle", ["circle_id": pair.id])
                        }
                    }
                } label: {
                    Label(table.activeCircleTitle, systemImage: "chevron.down.circle").lineLimit(1)
                }
            } else {
                Text(table.activeCircleTitle).font(.headline).lineLimit(1)
            }
            Spacer()
            Picker("视图", selection: $spatial) {
                Image(systemName: "square.grid.2x2").tag(false)
                Image(systemName: "square.stack.3d.up").accessibilityLabel("空间视图").tag(true)
            }.pickerStyle(.segmented).frame(width: 104)
        }
        .padding(.horizontal)
    }

    @ViewBuilder
    private var emptyTable: some View {
        Spacer()
        Image(systemName: "cup.and.saucer")
            .font(.system(size: 36)).foregroundStyle(unbezelCobalt)
        Text(table.emptyTitle)
            .font(.headline)
        Text(table.emptySubtitle)
            .font(.subheadline).foregroundStyle(.secondary).multilineTextAlignment(.center).padding(.horizontal)
        if !table.ready {
            Button("新建茶几") { creating = true }.buttonStyle(.borderedProminent)
        }
        Spacer()
    }

    private var cardGrid: some View {
        let columns = [GridItem(.adaptive(minimum: 145, maximum: 230), spacing: 12)]
        return ScrollView {
            LazyVGrid(columns: columns, spacing: 12) {
                ForEach(items) { item in
                    card(item)
                }
            }
            .padding(.horizontal)
            .padding(.bottom)
        }
        .refreshable { store.dispatchAction("table_refresh") }
    }

    @ViewBuilder
    private var tableFooter: some View {
        if selecting {
            Button("下载所选文件（\(selected.count)）") {
                for row in items where selected.contains(row.id) { take(row) }
                selected.removeAll(); selecting = false
            }.buttonStyle(.borderedProminent).disabled(selected.isEmpty).padding(.bottom, 8)
        } else if table.ready {
            Text(table.footerHint)
                .font(.caption).foregroundStyle(.secondary).padding(.horizontal).padding(.bottom, 6)
        }
    }

    private var tableContent: some View {
        VStack(spacing: 12) {
            if table.ready {
                tableHeader
            }
            if !table.message.isEmpty {
                HStack {
                    Text(table.message).font(.footnote)
                    Spacer()
                    Button {
                        store.dispatchAction("table_set_message", ["message": ""])
                    } label: { Image(systemName: "xmark.circle.fill") }
                }.padding(.horizontal).foregroundStyle(.secondary)
            }
            if items.isEmpty {
                emptyTable
            } else if spatial {
                space
            } else {
                cardGrid
            }
            tableFooter
        }
        .frame(maxWidth: .infinity)
        .background(Color(.systemGroupedBackground))
        .navigationTitle("共享茶几")
        .toolbar {
            ToolbarItemGroup(placement: .topBarTrailing) {
                if selecting {
                    Button("取消") { selected.removeAll(); selecting = false }
                } else {
                    if table.ready {
                        Menu {
                            Button("照片", systemImage: "photo") { targetNow(); pickingPhoto = true }
                            Button("文件", systemImage: "folder") { targetNow(); pickingFile = true }
                            Button("便签", systemImage: "note.text") { targetNow(); showingNote = true }
                        } label: { Image(systemName: "plus.circle.fill") }
                        .accessibilityLabel("放到茶几")
                        tableOptions
                    }
                }
            }
        }
        .onAppear {
            store.dispatchAction("table_refresh")
        }
        .onChange(of: circle) { _ in
            selecting = false
            selected.removeAll()
            previewID = nil
            target = ""
            showingNote = false
            note = ""
            removal = nil
            recall = nil
        }
    }

    private var previewContent: some View {
        NavigationStack {
            if let row = items.first(where: { $0.id == previewID }) {
                VStack(spacing: 18) {
                    if let url = row.fileURLs.first, let image = UIImage(contentsOfFile: url.path) {
                        Image(uiImage: image).resizable().scaledToFit()
                        Button { saveImage(url) } label: {
                            Label("保存到相册", systemImage: "photo.badge.arrow.down")
                        }
                    } else if let image = store.tablePreviews[row.key] { Image(uiImage: image).resizable().scaledToFit() }
                    if !row.text.isEmpty { ScrollView { Text(row.text).textSelection(.enabled) } }
                    if !row.note.isEmpty { Text(row.note).foregroundStyle(.secondary) }
                    action(row)
                }.padding().navigationTitle(row.name).navigationBarTitleDisplayMode(.inline)
                .toolbar { Button("完成") { previewID = nil } }
            } else { Text("该内容已撤回") }
        }
    }

    private var tableDialogs: some View {
        tableContent
            .alert("新建茶几", isPresented: $creating) {
                TextField("茶几名称", text: $newName)
                Button("取消", role: .cancel) { newName = "" }
                Button("创建") {
                    store.dispatchAction("table_create", ["name": newName])
                    newName = ""
                }.disabled(newName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            } message: { Text("先在自己的设备间共享，之后可邀请其他人。") }
            .confirmationDialog(removalTitle, isPresented: Binding(get: { removal != nil }, set: { if !$0 { removal = nil } }), titleVisibility: .visible, presenting: removal) { member in
                Button(removalTitle, role: .destructive) {
                    store.dispatchAction("table_leave_party", ["circle": member.circle, "party": member.id])
                }
            } message: { member in
                Text(member.id == member.circle ? "所有成员将失去访问权。已下载的文件会保留。" : "这会影响该成员的所有个人设备。已下载的文件会保留。")
            }
            .confirmationDialog("撤回这条内容？", isPresented: Binding(get: { recall != nil }, set: { if !$0 { recall = nil } }), titleVisibility: .visible, presenting: recall) { row in
                Button("撤回", role: .destructive) {
                    store.dispatchAction("table_recall_card", ["circle": row.circle, "key": row.key])
                }
            }
            .onChange(of: items.map(\.id)) { ids in selected.formIntersection(ids) }
    }

    var body: some View {
        tableDialogs
            .sheet(isPresented: Binding(get: { previewID != nil }, set: { if !$0 { previewID = nil } })) {
                previewContent
            }
            .fileImporter(isPresented: $pickingFile, allowedContentTypes: [.item]) { result in
                if case .success(let url) = result { store.postFile(url, circle: target) }
            }
            .photosPicker(isPresented: $pickingPhoto, selection: $photo, matching: .images)
            .onChange(of: photo) { item in
                guard let item else { return }
                let destination = target
                Task {
                    defer { photo = nil }
                    do {
                        guard let data = try await item.loadTransferable(type: Data.self) else { throw CocoaError(.fileReadUnknown) }
                        let ext = item.supportedContentTypes.first?.preferredFilenameExtension ?? "jpg"
                        let url = FileManager.default.temporaryDirectory.appendingPathComponent("IMG-\(UUID().uuidString.prefix(8)).\(ext)")
                        try data.write(to: url)
                        store.postFile(url, circle: destination, temporary: true)
                    } catch {
                        store.dispatchAction("table_set_message", ["circle": destination, "message": "无法读取照片"])
                    }
                }
            }
            .alert("放便签", isPresented: $showingNote) {
                TextField("输入或粘贴文字、链接", text: $note)
                Button("取消", role: .cancel) {}
                Button("放到茶几") {
                    if circle == target {
                        store.dispatchAction("table_post_note", [
                            "circle": target,
                            "text": note,
                            "request_id": UUID().uuidString,
                        ])
                    }
                    note = ""
                }.disabled(note.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
    }

    private var removalTitle: String {
        guard let member = removal else { return "" }
        if member.mine { return manages ? "解散茶几" : "退出茶几" }
        return "移出「\(member.label)」"
    }

    private var tableOptions: some View {
        Menu {
            if table.hasOnlineFiles {
                Button("选择文件", systemImage: "checkmark.circle") { selected.removeAll(); selecting = true }
            }
            Button("刷新", systemImage: "arrow.clockwise") { store.dispatchAction("table_refresh") }
            Divider()
            if manages {
                Menu("邀请附近的人", systemImage: "person.badge.plus") {
                    if candidates.isEmpty { Text("附近没有可邀请的设备") }
                    ForEach(candidates) { device in
                        Button(device.label) {
                            store.dispatchAction("table_invite", [
                                "circle": circle,
                                "code": device.fingerprint,
                                "addr": device.addr,
                            ])
                        }
                    }
                }
            }
            Menu("茶几成员", systemImage: "person.2") {
                ForEach(parties) { member in
                    if member.canRemove {
                        Button(member.displayLabel, role: .destructive) { removal = member }
                    } else { Text(member.displayLabel) }
                }
            }
            Button("新建茶几", systemImage: "plus") { creating = true }
            Button(manages ? "解散茶几" : "退出茶几", role: .destructive) { removal = parties.first { $0.mine } }
        } label: { Image(systemName: "ellipsis.circle") }.accessibilityLabel("茶几选项")
    }

    private func saveImage(_ url: URL) {
        Task {
            let access = await PHPhotoLibrary.requestAuthorization(for: .addOnly)
            guard access == .authorized || access == .limited else {
                store.dispatchAction("table_set_message", ["circle": circle, "message": "请在系统设置中允许添加照片"])
                previewID = nil
                return
            }
            do {
                try await PHPhotoLibrary.shared().performChanges {
                    PHAssetChangeRequest.creationRequestForAssetFromImage(atFileURL: url)
                }
                store.dispatchAction("table_set_message", ["circle": circle, "message": "已保存到相册"])
            } catch {
                store.dispatchAction("table_set_message", ["circle": circle, "message": "保存失败，可用分享菜单另存"])
            }
            previewID = nil
        }
    }

    @ViewBuilder private func action(_ row: TableCardUi) -> some View {
        if let fraction = row.fraction {
            VStack(alignment: .leading, spacing: 3) {
                ProgressView(value: fraction)
                Text(row.progressText ?? "")
                    .font(.caption2).monospacedDigit()
            }
        } else if !row.files.isEmpty {
            ShareLink(items: row.fileURLs) { Label("已下载", systemImage: "square.and.arrow.up") }
        } else if row.offline {
            Text(row.statusLabel).foregroundStyle(.secondary)
        } else {
            Button { take(row) } label: {
                Label(
                    row.primaryActionLabel,
                    systemImage: !row.text.isEmpty ? "doc.on.doc" : "arrow.down.circle.fill"
                )
            }
        }
    }

    private func card(_ row: TableCardUi) -> some View {
        let preview = store.tablePreviews[row.key]
        return VStack(alignment: .leading, spacing: 8) {
            Button {
                if selecting {
                    if row.text.isEmpty && row.online {
                        if !selected.insert(row.id).inserted { selected.remove(row.id) }
                    }
                } else if preview != nil || !row.text.isEmpty || !row.files.isEmpty { previewID = row.id }
                else { take(row) }
            } label: {
                VStack(alignment: .leading, spacing: 6) {
                    ZStack {
                        RoundedRectangle(cornerRadius: 10).fill(unbezelCobalt.opacity(0.06))
                        if let image = preview { Image(uiImage: image).resizable().scaledToFit() }
                        else if !row.text.isEmpty { Text(row.text).lineLimit(4).font(.subheadline).padding(8) }
                        else { Image(systemName: row.count > 1 ? "folder.fill" : "doc.fill").font(.largeTitle).foregroundStyle(unbezelCobalt) }
                    }.frame(height: 90).clipShape(RoundedRectangle(cornerRadius: 10))
                    Text(row.name).font(.subheadline.weight(.semibold)).lineLimit(1).truncationMode(.middle)
                    Text(row.metaText).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                }.frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
            }.buttonStyle(.plain)
            if selecting {
                if row.text.isEmpty && row.online {
                    Button {
                        if !selected.insert(row.id).inserted { selected.remove(row.id) }
                    } label: {
                        Image(systemName: selected.contains(row.id) ? "checkmark.circle.fill" : "circle")
                        Text(selected.contains(row.id) ? "已选择" : "选择").font(.footnote)
                    }.frame(height: 26)
                }
            } else { action(row).font(.footnote.weight(.medium)).frame(height: 26) }
        }
        .padding(10).background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 16))
        .contextMenu {
            Button("复制" + (row.text.isEmpty ? "文件名" : "便签")) {
                UIPasteboard.general.string = row.text.isEmpty ? row.name : row.text
            }
            if row.mine { Button("撤回", role: .destructive) { recall = row } }
            if row.text.isEmpty && row.online {
                Button("多选") { selecting = true; selected = [row.id] }
                if row.files.isEmpty { Button("下载") { take(row) } }
                else { ShareLink(items: row.fileURLs) }
            }
        }
    }

    private var space: some View {
        let scale = min(2.5, max(0.45, zoom * pinch))
        let ordered = items.sorted { $0.layer < $1.layer }
        let height = ordered.map { CGFloat($0.spatialY) }.max() ?? 0
        return ScrollView([.horizontal, .vertical]) {
            ZStack(alignment: .topLeading) {
                ForEach(ordered) { row in
                    card(row).frame(width: 166).scaleEffect(0.83, anchor: .topLeading)
                        .offset(x: CGFloat(row.spatialX), y: CGFloat(row.spatialY))
                }
            }.frame(width: 650, height: height + 200, alignment: .topLeading)
            .scaleEffect(scale, anchor: .topLeading)
            .frame(width: 650 * scale, height: (height + 200) * scale, alignment: .topLeading)
        }.simultaneousGesture(MagnificationGesture().updating($pinch) { value, state, _ in state = value }
            .onEnded { zoom = min(2.5, max(0.45, zoom * $0)) })
    }
}
