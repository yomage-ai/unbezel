import SwiftUI
import UniformTypeIdentifiers

private let unbezelCobalt = Color(red: 40.0 / 255.0, green: 78.0 / 255.0, blue: 245.0 / 255.0)

struct ContentView: View {
    @EnvironmentObject private var store: UnbezelStore
    @Environment(\.horizontalSizeClass) private var sizeClass
    @State private var selectedSection: AppSection = .connect

    enum AppSection: String, CaseIterable, Identifiable {
        case connect = "连接"
        case workspace = "剪贴板与文件"
        case remote = "电脑画面"
        case logs = "日志"

        var id: String { rawValue }

        var icon: String {
            switch self {
            case .connect: return "link.circle.fill"
            case .workspace: return "doc.on.clipboard.fill"
            case .remote: return "display"
            case .logs: return "terminal.fill"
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
        case .workspace:
            WorkspaceTabView()
        case .remote:
            RemotePreviewTabView()
        case .logs:
            LogsTabView()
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
                Text("\(peer.name) (\(peer.platform))")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            } else {
                Text("\(store.deviceFormFactor) · v\(store.currentAppVersion)")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            if let release = store.availableRelease {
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
    @State private var copiedAddress = false

    var body: some View {
        ScrollView {
            VStack(spacing: 16) {
                heroStatusCard
                discoveredPeersCard
                manualAndListenCard
                capabilitiesCard
                appVersionCard
            }
            .padding()
        }
        .background(Color(.systemGroupedBackground))
        .navigationTitle("Unbezel")
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Button {
                    store.refreshDiscovery()
                } label: {
                    Image(systemName: "arrow.clockwise")
                }
                .accessibilityLabel("刷新局域网设备")
            }
        }
    }

    private var heroStatusCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .center) {
                HStack(spacing: 8) {
                    Circle()
                        .fill(statusColor(store.mode))
                        .frame(width: 10, height: 10)
                    Text(store.mode.label)
                        .font(.headline)
                }
                Spacer()
                if let rtt = store.rttMs {
                    Text(String(format: "RTT %.1f ms", rtt))
                        .font(.caption.monospacedDigit().weight(.medium))
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                        .background(Color.green.opacity(0.14))
                        .foregroundStyle(.green)
                        .clipShape(Capsule())
                }
                Text("Pocket 模式")
                    .font(.caption.weight(.medium))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(unbezelCobalt.opacity(0.12))
                    .foregroundStyle(unbezelCobalt)
                    .clipShape(Capsule())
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
                        Text(peer.name)
                            .font(.subheadline.weight(.semibold))
                        Text("\(peer.platform) · \(peer.pixelWidth)×\(peer.pixelHeight)px")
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
            } else if store.mode == .listening || store.mode == .connecting {
                HStack {
                    VStack(alignment: .leading, spacing: 3) {
                        Text(store.mode == .listening ? "本机监听地址（电脑可直接连入）" : "正在建立 QUIC 加密连接...")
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

            Divider()

            VStack(alignment: .leading, spacing: 4) {
                LabeledContent("本机设备", value: "\(store.localDeviceName) (\(store.localDeviceId))")
                LabeledContent("局域网 IP", value: store.lanIp)
                LabeledContent("屏幕规格", value: store.displaySummary)
                LabeledContent("身份指纹", value: store.fingerprint)
            }
            .font(.caption)
            .foregroundStyle(.secondary)
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
    }

    private var discoveredPeersCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Label("附近发现的设备", systemImage: "dot.radiowaves.left.and.right")
                    .font(.headline)
                Spacer()
                Button("重新扫描") {
                    store.refreshDiscovery()
                }
                .font(.caption.weight(.medium))
            }

            if store.discoveredPeers.isEmpty {
                HStack(spacing: 10) {
                    ProgressView()
                    VStack(alignment: .leading, spacing: 2) {
                        Text("正在通过 Bonjour 扫描局域网中的 Unbezel 设备...")
                            .font(.subheadline)
                        Text("请确认 Mac / Windows 已开启监听，并与本机处于同一 Wi-Fi")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                .padding(.vertical, 8)
            } else {
                ForEach(store.discoveredPeers) { discovered in
                    let isCurrent = store.peer?.id == discovered.id && store.mode == .connected
                    HStack(spacing: 12) {
                        Image(systemName: iconForPlatform(discovered.platform))
                            .font(.title3)
                            .foregroundStyle(unbezelCobalt)
                            .frame(width: 36, height: 36)
                            .background(unbezelCobalt.opacity(0.1))
                            .clipShape(RoundedRectangle(cornerRadius: 8))
                        VStack(alignment: .leading, spacing: 2) {
                            Text(discovered.name)
                                .font(.subheadline.weight(.semibold))
                            Text("\(discovered.platform) · \(discovered.addr)")
                                .font(.caption.monospaced())
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        Button(isCurrent ? "已连接" : "连接") {
                            store.connect(to: discovered.addr)
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(isCurrent)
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

    private var manualAndListenCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            Label("手动直连 / 被动监听", systemImage: "network")
                .font(.headline)

            HStack(spacing: 8) {
                TextField("输入电脑地址，例如 192.168.2.100:54467", text: $store.targetInput)
                    .textFieldStyle(.roundedBorder)
                    .keyboardType(.asciiCapable)
                    .autocorrectionDisabled()
                    .textInputAutocapitalization(.never)
                Button("直连") {
                    store.connect()
                }
                .buttonStyle(.borderedProminent)
                .disabled(store.targetInput.trimmingCharacters(in: .whitespaces).isEmpty)
            }

            HStack(spacing: 10) {
                Button {
                    store.startListen()
                } label: {
                    Label(
                        store.mode == .connected ? "已连接（如需切换请先断开）" : "开启本机监听（供电脑连入）",
                        systemImage: "antenna.radiowaves.left.and.right"
                    )
                    .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .disabled(store.isBusyOrConnected)
            }
        }
        .padding()
        .background(Color(.systemBackground))
        .clipShape(RoundedRectangle(cornerRadius: 16))
    }

    private var capabilitiesCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            Label("当前设备角色与安全", systemImage: "shield.lefthalf.filled")
                .font(.headline)

            Text("本机以 Pocket 模式加入 Unbezel 桌面空间：支持双向剪贴板、BLAKE3 文件托盘及反向查看/操控电脑画面，不会误拦截 Mac/Windows 跨屏鼠标。")
                .font(.caption)
                .foregroundStyle(.secondary)

            Toggle(
                "允许已连接电脑 / AI 截屏本应用窗口与读取状态",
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
        case .available(let release):
            return "发现新版本 v\(release.version)，可前往 TestFlight 更新"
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
                    store.sendPickedFile(url: first)
                }
            case .failure(let error):
                store.appendLog(level: "error", message: "选择文件失败: \(error.localizedDescription)")
            }
        }
    }

    private var clipboardCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            Label("双向惰性剪贴板", systemImage: "doc.on.clipboard")
                .font(.headline)

            Text(store.clipboardStatus)
                .font(.caption)
                .foregroundStyle(.secondary)

            HStack(spacing: 10) {
                Button {
                    store.pushLocalClipboard()
                } label: {
                    Label("推送到电脑", systemImage: "arrow.up.doc")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .disabled(store.mode != .connected)

                Button {
                    store.pullRemoteClipboard()
                } label: {
                    Label("从电脑拉取", systemImage: "arrow.down.doc")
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
            Label("空间托盘（BLAKE3 校验传文件）", systemImage: "tray.and.arrow.up.fill")
                .font(.headline)

            Text("选择 iPhone / iPad 中的任意文件通过 QUIC 高速发往电脑；电脑拖给本机的文件会自动保存在「文件 -> 我的 iPhone/iPad -> Unbezel -> UnbezelInbox」。")
                .font(.caption)
                .foregroundStyle(.secondary)

            Button {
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
            Label("待接收文件（来自电脑）", systemImage: "tray.full.fill")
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
            Label("已接收文件（UnbezelInbox）", systemImage: "folder.fill")
                .font(.headline)

            if store.receivedFiles.isEmpty {
                Text("暂无已接收文件")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 6)
            } else {
                ForEach(store.receivedFiles) { file in
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(file.relativePath)
                                .font(.subheadline.weight(.medium))
                                .lineLimit(1)
                            Text("\(formatByteSize(file.bytes)) · BLAKE3 \(file.blake3Prefix)")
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
                    Text(store.peer.map { "目标：\($0.name) (\($0.platform))" } ?? "尚未连接电脑")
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
