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
        case remote = "电脑画面"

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
                    .fill(statusColor(store.mode))
                    .frame(width: 8, height: 8)
                Text(store.mode.label)
                    .font(.caption.weight(.semibold))
            }
            if let peer = store.peer {
                Text("\(peerTitle(peer.name)) (\(platformName(peer.platform)))")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            } else {
                Text("\(store.deviceFormFactor) · v\(store.currentAppVersion)")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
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

private func platformName(_ value: String) -> String {
    value.lowercased() == "macos" ? "macOS" : value
}

private func statusColor(_ mode: ConnectionMode) -> Color {
    switch mode {
    case .connected: return .green
    case .listening: return unbezelCobalt
    case .connecting: return .orange
    case .idle: return .secondary
    }
}

private func formatByteSize(_ bytes: UInt64) -> String {
    ByteCountFormatter.string(fromByteCount: Int64(bytes), countStyle: .file)
}

// MARK: - Tab 1: Connect & Discovery

private struct ConnectTabView: View {
    @EnvironmentObject private var store: UnbezelStore
    @FocusState private var addressFocused: Bool
    @State private var nearbyExpanded = false
    @State private var manualExpanded = false
    @State private var forgetPrompt = false
    @State private var copiedAddress = false

    var body: some View {
        ScrollView {
            VStack(spacing: 16) {
                heroStatusCard
                discoveredPeersCard
                manualAndListenCard
            }
            .padding()
        }
        .background(Color(.systemGroupedBackground))
        .navigationTitle("Unbezel")
        .onChange(of: store.mode) { _ in
            nearbyExpanded = false
            addressFocused = false
            if store.mode == .connected { manualExpanded = false }
        }
        .confirmationDialog("取消与“" + peerTitle(store.computer?.name ?? "") + "”的配对？", isPresented: $forgetPrompt, titleVisibility: .visible) {
            Button("断开并取消配对", role: .destructive) { store.forgetComputer() }
            Button("取消", role: .cancel) {}
        } message: { Text("将删除本机保存的设备身份和连接地址。再次连接时需要重新配对。") }
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                NavigationLink {
                    ScrollView {
                        VStack(spacing: 16) {
                            capabilitiesCard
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

    private var connectionTitle: String {
        if store.recovering { return "等待电脑上线" }
        guard store.mode == .idle, let saved = store.computer else { return store.mode.label }
        if saved.identityChanged { return "请重新配对" }
        return saved.paused ? "已断开" : "设备离线"
    }

    private var heroStatusCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .center) {
                HStack(spacing: 8) {
                    Circle()
                        .fill(statusColor(store.mode))
                        .frame(width: 10, height: 10)
                    Text(connectionTitle)
                        .font(.headline)
                }
                Spacer()
                if store.allowAgent {
                    Label("允许截屏", systemImage: "eye")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }

            if let peer = store.peer {
                HStack(spacing: 12) {
                    Image(systemName: peer.platform.lowercased().contains("win") ? "desktopcomputer" : "laptopcomputer")
                        .font(.title2)
                        .foregroundStyle(unbezelCobalt)
                        .frame(width: 40, height: 40)
                        .background(unbezelCobalt.opacity(0.1))
                        .clipShape(RoundedRectangle(cornerRadius: 10))
                    VStack(alignment: .leading, spacing: 2) {
                        Text(peerTitle(peer.name))
                            .font(.subheadline.weight(.semibold))
                        Text(platformName(peer.platform))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("断开", role: .destructive) {
                        store.stopSession()
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(.red)
                }
                .padding(12)
                .background(Color(.secondarySystemGroupedBackground))
                .clipShape(RoundedRectangle(cornerRadius: 12))
            } else if store.showsComputer, let saved = store.computer {
                HStack(spacing: 12) {
                    Image(systemName: saved.platform.lowercased().contains("win") ? "desktopcomputer" : "laptopcomputer")
                        .font(.title2).foregroundStyle(.secondary)
                        .frame(width: 40, height: 40)
                        .background(Color(.tertiarySystemFill), in: RoundedRectangle(cornerRadius: 9))
                    VStack(alignment: .leading, spacing: 4) {
                        Text(peerTitle(saved.name)).font(.subheadline.weight(.semibold)).lineLimit(1)
                        Text(store.mode == .connecting ? "正在验证设备身份" :
                            saved.identityChanged ? "请核对设备身份" :
                            saved.paused ? "已暂停自动连接" : saved.automatic ? "等待设备上线后自动连接" : "自动连接已关闭")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    if store.mode == .connecting {
                        Button("停止") { store.stopSession() }.buttonStyle(.bordered)
                    } else if !saved.identityChanged {
                        Button("立即重试") { store.retrySaved() }.buttonStyle(.bordered)
                    }
                }.padding(12)
                    .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 12))
            } else if store.mode == .listening || store.mode == .connecting {
                HStack {
                    VStack(alignment: .leading, spacing: 3) {
                        Text(store.mode == .listening ? "电脑可连接以下地址" : "正在连接电脑…")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        if !store.listenAddr.isEmpty {
                            Text(store.listenAddr)
                                .font(.subheadline.monospaced().weight(.semibold))
                        }
                    }
                    Spacer()
                    if !store.listenAddr.isEmpty {
                        Button(copiedAddress ? "已复制" : "复制") {
                            UIPasteboard.general.string = store.listenAddr
                            copiedAddress = true
                            DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                                copiedAddress = false
                            }
                        }
                        .buttonStyle(.bordered)
                    }
                    Button("停止", role: .destructive) {
                        store.stopSession()
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(.red)
                }
                .padding(12)
                .background(Color(.secondarySystemGroupedBackground))
                .clipShape(RoundedRectangle(cornerRadius: 12))
            }

            if store.showsComputer, let saved = store.computer {
                HStack {
                    Toggle("自动连接", isOn: Binding(get: { saved.automatic }, set: store.setAutoConnect))
                        .font(.subheadline).disabled(saved.identityChanged)
                    Menu {
                        Button("取消配对", role: .destructive) { forgetPrompt = true }
                    } label: {
                        Image(systemName: "ellipsis.circle").font(.title3).frame(width: 36, height: 36)
                    }.accessibilityLabel("设备选项")
                }
            }
            if !store.connectionHint.isEmpty {
                Text(store.connectionHint).font(.footnote).foregroundStyle(.secondary)
            }

            if store.mode != .connected {
                LabeledContent("本机配对码", value: store.fingerprint.isEmpty ? "生成中…" : store.fingerprint)
                    .font(.subheadline.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
    }

    private var discoveredPeersCard: some View {
        let connected = store.mode == .connected
        let peers = store.discoveredPeers.filter { !connected || $0.id != store.peer?.id }
        let expanded = !connected || nearbyExpanded
        return VStack(alignment: .leading, spacing: 12) {
            HStack {
                Button {
                    withAnimation(.easeInOut(duration: 0.2)) { nearbyExpanded.toggle() }
                } label: {
                    HStack {
                        Label("附近设备", systemImage: "dot.radiowaves.left.and.right")
                            .font(.headline)
                        if connected {
                            Text("\(peers.count)").foregroundStyle(.secondary)
                            Spacer()
                            Image(systemName: expanded ? "chevron.up" : "chevron.down")
                                .font(.footnote).foregroundStyle(.secondary)
                        }
                    }.contentShape(Rectangle())
                }.buttonStyle(.plain).disabled(!connected)
                Spacer(minLength: 0)
                if expanded {
                    Button("重新扫描") { store.refreshDiscovery() }
                        .font(.caption.weight(.medium))
                }
            }
            if expanded {
                if connected && !peers.isEmpty {
                    Text("切换设备前请先断开当前连接").font(.caption).foregroundStyle(.secondary)
                }
                if peers.isEmpty && connected {
                    Text("暂未发现其他设备").foregroundStyle(.secondary).font(.subheadline)
                } else if peers.isEmpty {
                    HStack(spacing: 10) {
                        ProgressView()
                        VStack(alignment: .leading, spacing: 2) {
                            Text("正在查找附近的电脑…")
                                .font(.subheadline)
                            Text("请在电脑上打开 Unbezel，并连接同一 Wi-Fi")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .padding(.vertical, 8)
                } else {
                    ForEach(peers) { discovered in
                        HStack(spacing: 12) {
                            Image(systemName: iconForPlatform(discovered.platform))
                                .font(.title3)
                                .foregroundStyle(unbezelCobalt)
                                .frame(width: 36, height: 36)
                                .background(unbezelCobalt.opacity(0.1))
                                .clipShape(RoundedRectangle(cornerRadius: 8))
                            VStack(alignment: .leading, spacing: 2) {
                                Text(peerTitle(discovered.name))
                                    .font(.subheadline.weight(.semibold))
                                    .lineLimit(2)
                                let duplicateName = peers.contains { $0.id != discovered.id && peerTitle($0.name) == peerTitle(discovered.name) }
                                Text(duplicateName ? "\(platformName(discovered.platform)) · \(discovered.addr)" : platformName(discovered.platform))
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                            Spacer()
                            Button("连接") {
                                store.connect(to: discovered)
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(store.isBusyOrConnected)
                        }
                        .padding(10)
                        .background(Color(.secondarySystemGroupedBackground))
                        .clipShape(RoundedRectangle(cornerRadius: 12))
                    }
                }
            }
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
    }

    private var manualAndListenCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            DisclosureGroup(isExpanded: $manualExpanded) {
                HStack(spacing: 8) {
                    TextField("输入电脑地址，例如 192.168.2.100:54467", text: $store.targetInput)
                        .textFieldStyle(.roundedBorder)
                        .focused($addressFocused)
                        .submitLabel(.go)
                        .onSubmit { addressFocused = false; store.connect() }
                        .disabled(store.isBusyOrConnected)
                        .keyboardType(.asciiCapable)
                        .autocorrectionDisabled()
                        .textInputAutocapitalization(.never)
                    Button("直连") {
                        addressFocused = false
                        store.connect()
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(store.isBusyOrConnected || store.targetInput.trimmingCharacters(in: .whitespaces).isEmpty)
                }

                HStack(spacing: 10) {
                    Button {
                        store.startListen()
                    } label: {
                        Label(
                            store.mode == .connected ? "已连接（如需切换请先断开）" : "等待电脑连接",
                            systemImage: "antenna.radiowaves.left.and.right"
                        )
                        .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.bordered)
                    .disabled(store.isBusyOrConnected)
                }
            } label: {
                Label("其他连接方式", systemImage: "network")
                    .font(.headline).foregroundStyle(.primary)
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
                "允许已连接的电脑或 AI 截取本应用画面并读取状态",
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

    private func iconForPlatform(_ platform: String) -> String {
        let lower = platform.lowercased()
        if lower.contains("win") { return "desktopcomputer" }
        if lower.contains("mac") { return "laptopcomputer" }
        if lower.contains("android") || lower.contains("ios") { return "iphone" }
        return "server.rack"
    }
}

// MARK: - Tab 2: Clipboard & Spatial Shelf

private struct WorkspaceTabView: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var showFileImporter = false
    @State private var fileRecipient: String?
    @State private var recipientChanged = false

    var body: some View {
        ScrollView {
            VStack(spacing: 16) {
                clipboardCard
                shelfSendCard
                if !store.parkedItems.isEmpty {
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
                    guard let fileRecipient, store.peer?.id == fileRecipient, store.mode == .connected else {
                        recipientChanged = true
                        return
                    }
                    store.sendPickedFile(url: first)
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

            Text(store.clipboardStatus)
                .font(.caption)
                .foregroundStyle(.secondary)

            HStack(spacing: 10) {
                Button {
                    store.pushLocalClipboard()
                } label: {
                    Label("复制到电脑", systemImage: "arrow.up.doc")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .disabled(store.mode != .connected)

                Button {
                    store.pullRemoteClipboard()
                } label: {
                    Label("从电脑复制", systemImage: "arrow.down.doc")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .disabled(store.mode != .connected)
            }

            if !store.lastRemoteClipboard.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text("最近同步内容")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.secondary)
                    Text(store.lastRemoteClipboard)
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

            Text(store.peer.map { "发送给「\(peerTitle($0.name))」" } ?? "请先在「连接」页连接电脑。")
                .font(.caption)
                .foregroundStyle(.secondary)

            Button {
                fileRecipient = store.peer?.id
                showFileImporter = true
            } label: {
                Label("选择文件发给电脑", systemImage: "plus.circle.fill")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .disabled(store.mode != .connected)
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
    }

    private var parkedShelfCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            Label("待接收文件", systemImage: "tray.full.fill")
                .font(.headline)

            ForEach(store.parkedItems) { item in
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(item.summary)
                            .font(.subheadline.weight(.semibold))
                        Text("来自 \(item.source) · \(formatByteSize(item.totalBytes))")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("接收") {
                        store.takeShelfItem(item)
                    }
                    .buttonStyle(.borderedProminent)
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

            if store.receivedFiles.isEmpty {
                Text("暂无已接收文件")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 6)
            } else {
                Text("在「文件」中打开本机的 Unbezel → UnbezelInbox 文件夹。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                ForEach(store.receivedFiles) { file in
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(file.relativePath)
                                .font(.subheadline.weight(.medium))
                                .lineLimit(1)
                            Text(formatByteSize(file.bytes))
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

    var body: some View {
        ScrollView {
            VStack(spacing: 16) {
                controlHeaderCard
                screenshotSurfaceCard
                remoteKeyboardAndScrollCard
            }
            .padding()
        }
        .background(Color(.systemGroupedBackground))
        .navigationTitle("电脑画面")
    }

    private var controlHeaderCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text(store.peer.map { "目标：\(peerTitle($0.name)) (\(platformName($0.platform)))" } ?? "尚未连接电脑")
                        .font(.headline)
                    Text("轻点画面即可在电脑对应位置点击（需电脑开启允许远端操控）")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Spacer()
                Button {
                    store.refreshRemoteScreenshot()
                } label: {
                    if store.isLoadingScreenshot {
                        ProgressView()
                    } else {
                        Label("刷新画面", systemImage: "camera.viewfinder")
                    }
                }
                .buttonStyle(.borderedProminent)
                .disabled(store.mode != .connected || store.isLoadingScreenshot)
            }

            Toggle("轻点触发右键点击（关闭为左键）", isOn: $rightClickMode)
                .font(.caption)
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
    }

    private var screenshotSurfaceCard: some View {
        VStack(spacing: 10) {
            if let err = store.remoteError {
                Label(err, systemImage: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }

            if let image = store.remoteScreenshot {
                let aspect = max(image.size.width / max(image.size.height, 1), 0.4)
                GeometryReader { geo in
                    Image(uiImage: image)
                        .resizable()
                        .scaledToFit()
                        .frame(width: geo.size.width, height: geo.size.height)
                        .contentShape(Rectangle())
                        .gesture(
                            DragGesture(minimumDistance: 0)
                                .onEnded { value in
                                    let nx = value.location.x / max(geo.size.width, 1)
                                    let ny = value.location.y / max(geo.size.height, 1)
                                    store.sendRemoteClick(
                                        normalizedX: nx,
                                        normalizedY: ny,
                                        button: rightClickMode ? 1 : 0,
                                        count: 1
                                    )
                                }
                        )
                }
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
                    Text("点击「刷新画面」查看已连接电脑的实时屏幕")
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
                .disabled(store.mode != .connected)

                Button {
                    store.sendRemoteScroll(dx: 0, dy: -5)
                } label: {
                    Label("向下滚动", systemImage: "arrow.down")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .disabled(store.mode != .connected)
            }

            HStack(spacing: 8) {
                TextField("输入文本发送到电脑焦点窗口...", text: $store.remoteTypeInput)
                    .textFieldStyle(.roundedBorder)
                Button("发送") {
                    store.sendRemoteText()
                }
                .buttonStyle(.borderedProminent)
                .disabled(store.mode != .connected || store.remoteTypeInput.isEmpty)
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

// MARK: Shared coffee table
private struct CoffeeTableView: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var choice = ""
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
    @State private var targetPeer: String?
    @State private var zoom: CGFloat = 1
    @GestureState private var pinch: CGFloat = 1

    private var circle: String {
        store.table.circles.contains(where: { $0[0] == choice }) ? choice : store.table.circles.first?.first ?? ""
    }
    private var items: [MobileCard] { store.table.cards.filter { $0.circle == circle } }
    private var connected: Bool { store.mode == .connected }
    private func targetNow() { target = circle; targetPeer = store.peer?.id }
    private func take(_ row: MobileCard) {
        if !row.text.isEmpty { UIPasteboard.general.string = row.text; store.table.message = "已复制便签" }
        else if row.progress == nil { store.tableRequest("take", key: row.id) }
    }

    var body: some View {
        VStack(spacing: 12) {
            if connected && !circle.isEmpty {
                HStack {
                    let title = store.table.circles.first { $0[0] == circle }?[1] ?? "共享茶几"
                    if store.table.circles.count > 1 {
                        Menu {
                            ForEach(store.table.circles, id: \.first) { pair in
                                Button(pair[1]) { choice = pair[0] }
                            }
                        } label: {
                            Label(title, systemImage: "chevron.down.circle").lineLimit(1)
                        }
                    } else {
                        Text(title).font(.headline).lineLimit(1)
                    }
                    Spacer()
                    Picker("视图", selection: $spatial) {
                        Image(systemName: "square.grid.2x2").tag(false)
                        Image(systemName: "square.stack.3d.up").accessibilityLabel("空间视图").tag(true)
                    }.pickerStyle(.segmented).frame(width: 104)
                }
                .padding(.horizontal)
            }
            if !store.table.message.isEmpty {
                HStack {
                    Text(store.table.message).font(.footnote)
                    Spacer()
                    Button { store.table.message = "" } label: { Image(systemName: "xmark.circle.fill") }
                }.padding(.horizontal).foregroundStyle(.secondary)
            }
            if !connected || items.isEmpty {
                Spacer()
                Image(systemName: connected ? "cup.and.saucer" : "link")
                    .font(.system(size: 36)).foregroundStyle(unbezelCobalt)
                Text(!connected ? "先连接电脑" : circle.isEmpty ? "暂无茶几" : "茶几上还没有内容")
                    .font(.headline)
                Text(!connected ? "在「连接」页连接同一局域网中的电脑" :
                    circle.isEmpty ? "请在电脑上创建茶几并允许这台设备使用" :
                    store.table.gateway ? "点击右上角的加号，放一张照片或一份文件" : "等待电脑分享文件")
                    .font(.subheadline).foregroundStyle(.secondary).multilineTextAlignment(.center).padding(.horizontal)
                Spacer()
            } else if spatial { space }
            else {
                ScrollView {
                    LazyVGrid(columns: [GridItem(.adaptive(minimum: 145, maximum: 230), spacing: 12)], spacing: 12) {
                        ForEach(items) { card($0) }
                    }.padding(.horizontal).padding(.bottom)
                }.refreshable { store.tableRequest("refresh") }
            }
            if selecting {
                Button("下载所选文件（\(selected.count)）") {
                    for row in items where selected.contains(row.id) { take(row) }
                    selected.removeAll(); selecting = false
                }.buttonStyle(.borderedProminent).disabled(selected.isEmpty).padding(.bottom, 8)
            } else if connected && !circle.isEmpty {
                Text(store.table.gateway ? "手机上传的内容由电脑临时保管，退出电脑端后清除" : "当前仅显示直连电脑的内容，更新电脑端可使用完整茶几")
                    .font(.caption).foregroundStyle(.secondary).padding(.horizontal).padding(.bottom, 6)
            }
        }
        .frame(maxWidth: .infinity)
        .background(Color(.systemGroupedBackground))
        .navigationTitle("共享茶几")
        .toolbar {
            ToolbarItemGroup(placement: .topBarTrailing) {
                if connected {
                    Button { store.tableRequest("refresh") } label: { Image(systemName: "arrow.clockwise") }
                    if items.contains(where: { $0.text.isEmpty }) {
                        Button(selecting ? "取消" : "选择") { selected.removeAll(); selecting.toggle() }
                    }
                    if store.table.gateway && !circle.isEmpty && !selecting {
                        Menu {
                            Button("照片", systemImage: "photo") { targetNow(); pickingPhoto = true }
                            Button("文件", systemImage: "folder") { targetNow(); pickingFile = true }
                            Button("便签", systemImage: "note.text") { targetNow(); showingNote = true }
                        } label: { Image(systemName: "plus.circle.fill") }
                    }
                }
            }
        }
        .onChange(of: circle) { _ in selecting = false; selected.removeAll(); previewID = nil }
        .onChange(of: items.map(\.id)) { ids in selected.formIntersection(ids) }
        .sheet(isPresented: Binding(get: { previewID != nil }, set: { if !$0 { previewID = nil } })) {
            NavigationStack {
                if let row = items.first(where: { $0.id == previewID }) {
                    VStack(spacing: 18) {
                        if let url = row.files.first, let image = UIImage(contentsOfFile: url.path) {
                            Image(uiImage: image).resizable().scaledToFit()
                            Button { saveImage(url) } label: {
                                Label("保存到相册", systemImage: "photo.badge.arrow.down")
                            }
                        } else if let image = row.preview { Image(uiImage: image).resizable().scaledToFit() }
                        if !row.text.isEmpty { ScrollView { Text(row.text).textSelection(.enabled) } }
                        if !row.note.isEmpty { Text(row.note).foregroundStyle(.secondary) }
                        action(row)
                    }.padding().navigationTitle(row.name).navigationBarTitleDisplayMode(.inline)
                    .toolbar { Button("完成") { previewID = nil } }
                } else { Text("该内容已撤回") }
            }
        }
        .fileImporter(isPresented: $pickingFile, allowedContentTypes: [.item]) { result in
            if case .success(let url) = result { store.postFile(url, circle: target, peerID: targetPeer) }
        }
        .photosPicker(isPresented: $pickingPhoto, selection: $photo, matching: .images)
        .onChange(of: photo) { item in
            guard let item else { return }
            let peer = targetPeer, destination = target
            Task {
                defer { photo = nil }
                do {
                    guard let data = try await item.loadTransferable(type: Data.self) else { throw CocoaError(.fileReadUnknown) }
                    let ext = item.supportedContentTypes.first?.preferredFilenameExtension ?? "jpg"
                    let url = FileManager.default.temporaryDirectory.appendingPathComponent("IMG-\(UUID().uuidString.prefix(8)).\(ext)")
                    try data.write(to: url)
                    store.postFile(url, circle: destination, peerID: peer, temporary: true)
                } catch { store.table.message = "无法读取照片" }
            }
        }
        .alert("放便签", isPresented: $showingNote) {
            TextField("输入或粘贴文字、链接", text: $note)
            Button("取消", role: .cancel) {}
            Button("放到茶几") {
                if store.peer?.id == targetPeer { store.tableRequest("post", circle: target, text: note) }
                note = ""
            }.disabled(note.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
        }
    }

    private func saveImage(_ url: URL) {
        Task {
            let access = await PHPhotoLibrary.requestAuthorization(for: .addOnly)
            guard access == .authorized || access == .limited else {
                store.table.message = "请在系统设置中允许添加照片"
                previewID = nil
                return
            }
            do {
                try await PHPhotoLibrary.shared().performChanges {
                    PHAssetChangeRequest.creationRequestForAssetFromImage(atFileURL: url)
                }
                store.table.message = "已保存到相册"
            } catch { store.table.message = "保存失败，可用分享菜单另存" }
            previewID = nil
        }
    }

    @ViewBuilder private func action(_ row: MobileCard) -> some View {
        if let fraction = row.progress {
            VStack(alignment: .leading, spacing: 3) {
                ProgressView(value: fraction)
                Text("\(Int(fraction * 100))%  " + (row.rate > 0 ? formatByteSize(row.rate) + "/s" : "正在接收"))
                    .font(.caption2).monospacedDigit()
            }
        } else if !row.files.isEmpty {
            ShareLink(items: row.files) { Label("已下载", systemImage: "square.and.arrow.up") }
        } else {
            Button { take(row) } label: {
                Label(!row.text.isEmpty ? "复制" : row.failed ? "重试" : "下载",
                      systemImage: !row.text.isEmpty ? "doc.on.doc" : "arrow.down.circle.fill")
            }
        }
    }

    private func card(_ row: MobileCard) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Button {
                if selecting {
                    if row.text.isEmpty {
                        if !selected.insert(row.id).inserted { selected.remove(row.id) }
                    }
                } else if row.preview != nil || !row.text.isEmpty || !row.files.isEmpty { previewID = row.id }
                else { take(row) }
            } label: {
                VStack(alignment: .leading, spacing: 6) {
                    ZStack {
                        RoundedRectangle(cornerRadius: 10).fill(unbezelCobalt.opacity(0.06))
                        if let image = row.preview { Image(uiImage: image).resizable().scaledToFit() }
                        else if !row.text.isEmpty { Text(row.text).lineLimit(4).font(.subheadline).padding(8) }
                        else { Image(systemName: row.count > 1 ? "folder.fill" : "doc.fill").font(.largeTitle).foregroundStyle(unbezelCobalt) }
                    }.frame(height: 90).clipShape(RoundedRectangle(cornerRadius: 10))
                    Text(row.name).font(.subheadline.weight(.semibold)).lineLimit(1).truncationMode(.middle)
                    Text([row.owner, row.count > 1 ? "\(row.count) 个文件" : "", row.text.isEmpty ? formatByteSize(row.bytes) : ""]
                        .filter { !$0.isEmpty }.joined(separator: " · ")).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                }.frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
            }.buttonStyle(.plain)
            if selecting {
                if row.text.isEmpty {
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
            Button("复制" + (row.text.isEmpty ? "文件名" : "便签")) { UIPasteboard.general.string = row.text.isEmpty ? row.name : row.text }
            if row.text.isEmpty {
                Button("多选") { selecting = true; selected = [row.id] }
                if row.files.isEmpty { Button("下载") { take(row) } }
                else { ShareLink(items: row.files) }
            }
        }
    }

    private var space: some View {
        let scale = min(2.5, max(0.45, zoom * pinch))
        let ordered = items.sorted { $0.layer < $1.layer }
        let height = ordered.enumerated().map { spatialY($0.element, $0.offset) }.max() ?? 0
        return ScrollView([.horizontal, .vertical]) {
            ZStack(alignment: .topLeading) {
                ForEach(Array(ordered.enumerated()), id: \.element.id) { index, row in
                    card(row).frame(width: 166).scaleEffect(0.83, anchor: .topLeading)
                        .offset(x: 16 + CGFloat(row.position?.first ?? (Double((row.slot ?? index) % 3) / 2)) * 478,
                                y: spatialY(row, index))
                }
            }.frame(width: 650, height: height + 200, alignment: .topLeading)
            .scaleEffect(scale, anchor: .topLeading)
            .frame(width: 650 * scale, height: (height + 200) * scale, alignment: .topLeading)
        }.simultaneousGesture(MagnificationGesture().updating($pinch) { value, state, _ in state = value }
            .onEnded { zoom = min(2.5, max(0.45, zoom * $0)) })
    }
    private func spatialY(_ row: MobileCard, _ index: Int) -> CGFloat {
        if let p = row.position, p.count == 2 { return 16 + CGFloat(p[1]) * 256 }
        return 16 + CGFloat((row.slot ?? index) / 3) * 174
    }
}
