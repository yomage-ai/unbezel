import SwiftUI
import UniformTypeIdentifiers

/// The stage shows and selects, the rows act. Without a choice the first online device is shown
/// selected, but a file or screen target is only set by pressing that device's own button.
struct DevicesView: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var chosen: String?
    @State private var addingDevice = false
    @State private var updatePlan: UpdatePlanUi?
    @State private var removing: PersonalMemberUi?
    @State private var leaving = false
    @State private var viewingScreen = false
    @State private var pickingFile = false
    /// Fixed when the button is pressed, before the system picker covers the app.
    @State private var fileRecipient: String?
    @State private var recipientChanged = false

    private var personal: PersonalUiSnapshot { store.snapshot.personal }
    private var selected: PersonalMemberUi? {
        personal.members.first { $0.fingerprint == chosen } ?? personal.members.first { $0.route != nil }
    }

    var body: some View {
        page
            .fileImporter(
                isPresented: $pickingFile,
                allowedContentTypes: [.item],
                allowsMultipleSelection: false
            ) { send($0) }
            .alert("接收设备已变更，文件未发送", isPresented: $recipientChanged) {
                Button("好", role: .cancel) {}
            }
            .fullScreenCover(isPresented: $viewingScreen) { RemoteView().environmentObject(store) }
            .sheet(isPresented: $addingDevice) { AddDeviceSheet().environmentObject(store) }
            .sheet(item: $updatePlan) { UpdatePlanSheet(plan: $0).environmentObject(store) }
            .alert(
                "移除「\(removing?.displayName ?? "")」？",
                isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } }),
                presenting: removing
            ) { member in
                Button("移除", role: .destructive) {
                    store.dispatchAction("remove_member", ["fingerprint": member.id])
                }
                Button("取消", role: .cancel) {}
            } message: { _ in Text(personal.removeMemberWarning) }
            .onChange(of: personal.pending?.token) { token in
                // The invitation is answered on this page, so nothing may cover it.
                guard token != nil else { return }
                addingDevice = false
                viewingScreen = false
            }
    }

    private var page: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                if personal.blocked { blockedNotice }
                if let invitation = personal.pending { InvitationCard(invitation: invitation) }
                stage
                if personal.joined {
                    devicesCard
                } else {
                    NearbyPeers(onPaired: {}).unbezelCard()
                }
                ThisDeviceRow()
                if personal.joined {
                    Button("本机退出个人空间") { leaving = true }
                        .font(.subheadline)
                        .foregroundStyle(UnbezelPalette.secondary)
                        .frame(minHeight: 44)
                        .padding(.horizontal, 8)
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 8)
            .frame(maxWidth: 720)
            .frame(maxWidth: .infinity)
        }
        .background(UnbezelPalette.page)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .topBarLeading) {
                Image("UnbezelLogo")
                    .resizable()
                    .scaledToFit()
                    .frame(height: 44)
                    .accessibilityLabel("Unbezel")
            }
            ToolbarItem(placement: .topBarTrailing) { SettingsLink() }
        }
        .alert("本机退出个人空间？", isPresented: $leaving) {
            Button("退出", role: .destructive) { store.dispatchAction("leave_space") }
            Button("取消", role: .cancel) {}
        } message: { Text(personal.leaveSpaceWarning) }
    }

    private var blockedNotice: some View {
        HStack(spacing: 12) {
            IconBadge(icon: "exclamationmark.triangle", tint: UnbezelPalette.warn, fill: UnbezelPalette.warn.opacity(0.12))
            VStack(alignment: .leading, spacing: 2) {
                Text("名册未能保存，已暂停连接").font(.subheadline.weight(.semibold))
                Text("重新保存后会自动恢复连接。").font(.caption)
            }
            .foregroundStyle(UnbezelPalette.warn)
            Spacer(minLength: 0)
            Button("重新保存") { store.dispatchAction("retry_space") }
                .font(.subheadline.weight(.semibold))
                .frame(minHeight: 44)
        }
        .unbezelCard(fill: UnbezelPalette.warnSoft, border: UnbezelPalette.warn.opacity(0.25))
    }

    @ViewBuilder
    private var stage: some View {
        let thisDevice = StageScreen(key: nil, name: "本机", kind: "mobile")
        if personal.joined {
            DeviceStage(
                screens: personal.members.filter { $0.route != nil }
                    .map { StageScreen(key: $0.fingerprint, name: $0.displayName, kind: $0.platformKind) } + [thisDevice],
                selectedKey: selected?.fingerprint,
                hint: nil,
                onSelect: { chosen = $0 }
            )
        } else {
            DeviceStage(
                screens: [StageScreen(key: nil, name: "你的电脑", kind: "windows"), thisDevice],
                selectedKey: nil,
                hint: "在同一局域网的电脑、手机或平板上打开 Unbezel",
                onSelect: { _ in }
            )
        }
    }

    private var devicesCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text("我的设备").font(.headline)
                    Text(personal.deviceCountText).font(.caption).foregroundStyle(UnbezelPalette.secondary)
                }
                Spacer()
                Button { addingDevice = true } label: {
                    Label("添加设备", systemImage: "plus")
                        .font(.subheadline.weight(.semibold))
                        .padding(.horizontal, 12)
                        .frame(minHeight: 44)
                        .background(UnbezelPalette.wash, in: RoundedRectangle(cornerRadius: 10))
                }
                .buttonStyle(.plain)
                .foregroundStyle(unbezelCobalt)
            }
            if let plan = personal.updates {
                Button { updatePlan = plan } label: {
                    HStack {
                        Text(plan.summary).multilineTextAlignment(.leading)
                        Spacer()
                        Image(systemName: "chevron.right")
                    }
                    .font(.subheadline.weight(.medium))
                    .padding(.horizontal, 12)
                    .frame(minHeight: 44)
                    .background(UnbezelPalette.wash, in: RoundedRectangle(cornerRadius: 12))
                }
                .buttonStyle(.plain)
                .foregroundStyle(unbezelCobalt)
            }
            if personal.members.isEmpty {
                Text("还没有其他设备。添加自己的电脑、手机或平板后即可互传。")
                    .font(.subheadline)
                    .foregroundStyle(UnbezelPalette.secondary)
            }
            VStack(spacing: 4) {
                ForEach(personal.members) { member in
                    let active = member.id == selected?.id
                    MemberRow(
                        member: member,
                        active: active,
                        onSelect: { chosen = member.id },
                        onRemove: { removing = member }
                    )
                    if active, let route = member.route { actions(route) }
                }
            }
            if personal.pairing { WaitingRow(text: "等待另一台设备确认…") }
            if personal.remaining > 0 {
                Text("还有 \(personal.remaining) 台设备待同步").font(.caption).foregroundStyle(UnbezelPalette.secondary)
            }
            if !personal.message.isEmpty {
                Text(personal.message).font(.caption).foregroundStyle(UnbezelPalette.secondary)
            }
        }
        .unbezelCard()
    }

    private func actions(_ route: String) -> some View {
        HStack(spacing: 8) {
            Button {
                guard store.dispatchAction("select_file_target", ["route": route]) else { return }
                fileRecipient = route
                pickingFile = true
            } label: { Label("发文件", systemImage: "arrow.up") }
                .buttonStyle(ActionButtonStyle(primary: true))
            Button {
                guard store.dispatchAction("select_view_target", ["route": route]) else { return }
                store.refreshRemoteScreenshot()
                viewingScreen = true
            } label: { Label("看画面", systemImage: "eye") }
                .buttonStyle(ActionButtonStyle())
        }
        .padding(.vertical, 4)
    }

    private func send(_ result: Result<[URL], Error>) {
        switch result {
        case .success(let urls):
            guard let file = urls.first else { return }
            guard let fileRecipient, store.snapshot.files.fileTarget == fileRecipient else {
                recipientChanged = true
                return
            }
            store.sendPickedFile(url: file, expectedTarget: fileRecipient)
        case .failure(let error):
            store.appendLog(level: "error", message: "选择文件失败: \(error.localizedDescription)")
        }
    }
}

/// Opens the settings page from the top right of a page.
struct SettingsLink: View {
    @EnvironmentObject private var store: UnbezelStore

    var body: some View {
        NavigationLink { SettingsView() } label: {
            Image(systemName: "slider.horizontal.3")
                .foregroundStyle(UnbezelPalette.ink)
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

private struct InvitationCard: View {
    @EnvironmentObject private var store: UnbezelStore
    let invitation: PendingInvitationUi

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("「\(invitation.name)」请求加入我的设备").font(.headline)
            PairingCode(code: invitation.code)
            Text("请核对两端配对码。加入后将同步剪贴板，可互传文件并使用设备支持的画面和键鼠功能。请仅添加自己的设备。")
                .font(.caption)
                .foregroundStyle(UnbezelPalette.secondary)
            HStack(spacing: 8) {
                Button("拒绝") { respond(false) }.buttonStyle(ActionButtonStyle())
                Button("加入我的设备") { respond(true) }.buttonStyle(ActionButtonStyle(primary: true))
            }
        }
        .unbezelCard(border: unbezelCobalt)
    }

    private func respond(_ accept: Bool) {
        store.dispatchAction("respond_pair", ["token": invitation.token, "accept": accept])
    }
}

private struct PairingCode: View {
    let code: String

    var body: some View {
        Text(code)
            .font(.system(.headline, design: .monospaced))
            .textSelection(.enabled)
            .padding(14)
            .frame(maxWidth: .infinity)
            .background(UnbezelPalette.muted, in: RoundedRectangle(cornerRadius: 12))
    }
}

private struct WaitingRow: View {
    let text: String

    var body: some View {
        HStack(spacing: 10) {
            ProgressView()
            Text(text).font(.subheadline)
        }
        .frame(minHeight: 32)
    }
}

private struct MemberRow: View {
    @EnvironmentObject private var store: UnbezelStore
    let member: PersonalMemberUi
    let active: Bool
    let onSelect: () -> Void
    let onRemove: () -> Void

    var body: some View {
        HStack(spacing: 0) {
            Button(action: onSelect) {
                HStack(spacing: 12) {
                    IconBadge(
                        icon: iconForPlatformKind(member.platformKind),
                        tint: member.online ? unbezelCobalt : UnbezelPalette.secondary,
                        fill: active ? UnbezelPalette.surface : (member.online ? UnbezelPalette.wash : UnbezelPalette.muted)
                    )
                    VStack(alignment: .leading, spacing: 2) {
                        Text(member.displayName)
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(member.online ? UnbezelPalette.ink : UnbezelPalette.secondary)
                            .lineLimit(2)
                            .multilineTextAlignment(.leading)
                        Text("\(member.statusText) · \(member.platformLabel)")
                            .font(.caption)
                            .foregroundStyle(member.online && !member.paused ? UnbezelPalette.ok : UnbezelPalette.secondary)
                    }
                    Spacer(minLength: 0)
                }
                .padding(.vertical, 8)
                .padding(.leading, 6)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityAddTraits(active ? .isSelected : [])
            Menu {
                Section("配对码 \(member.code)") {
                    Button(member.paused ? "恢复连接" : "暂停连接") {
                        store.dispatchAction("pause_member", ["fingerprint": member.id, "paused": !member.paused])
                    }
                    Button("移除设备", role: .destructive, action: onRemove)
                }
            } label: {
                Image(systemName: "ellipsis")
                    .foregroundStyle(UnbezelPalette.secondary)
                    .frame(width: 44, height: 44)
                    .contentShape(Rectangle())
            }
            .accessibilityLabel("管理" + member.displayName)
        }
        .background(active ? UnbezelPalette.wash : Color.clear, in: RoundedRectangle(cornerRadius: 12))
    }
}

/// Name and pairing code of this device, like the desktop's status bar.
private struct ThisDeviceRow: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var copied = false

    var body: some View {
        Button {
            // Written through the coordinator, so the code is not synced to the other devices.
            PasteboardCoordinator.shared.writeLocal(text: store.fingerprint, sensitive: false)
            copied = true
            Task {
                try? await Task.sleep(nanoseconds: 1_500_000_000)
                copied = false
            }
        } label: {
            HStack(spacing: 8) {
                Image(systemName: "iphone").foregroundStyle(UnbezelPalette.secondary)
                Text(store.localDeviceName).font(.footnote.weight(.semibold)).lineLimit(1)
                Spacer(minLength: 4)
                Text(copied ? "已复制" : "配对码").font(.footnote).foregroundStyle(UnbezelPalette.secondary)
                Text(store.fingerprint)
                    .font(.system(.footnote, design: .monospaced).weight(.semibold))
                    .lineLimit(1)
                    .layoutPriority(1)
                Image(systemName: copied ? "checkmark" : "doc.on.doc").foregroundStyle(UnbezelPalette.secondary)
            }
            .padding(.horizontal, 8)
            .frame(minHeight: 44)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("本机 \(store.localDeviceName)，配对码 \(store.fingerprint)")
        .accessibilityHint("复制配对码")
    }
}

private struct NearbyPeers: View {
    @EnvironmentObject private var store: UnbezelStore
    @State private var pairing: NearbyPeerUi?
    let onPaired: () -> Void

    private var personal: PersonalUiSnapshot { store.snapshot.personal }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("附近设备").font(.headline)
                Spacer()
                Button("重新扫描") { store.refreshDiscovery() }
                    .font(.subheadline.weight(.semibold))
                    .frame(minHeight: 44)
            }
            if personal.pairing { WaitingRow(text: "等待另一台设备确认…") }
            if !personal.joined, !personal.message.isEmpty {
                Text(personal.message).font(.caption).foregroundStyle(UnbezelPalette.secondary)
            }
            if store.snapshot.nearbyPeers.isEmpty {
                WaitingRow(text: "正在查找附近设备…")
                Text("请在另一台设备上打开 Unbezel，并连接同一网络")
                    .font(.caption)
                    .foregroundStyle(UnbezelPalette.secondary)
            }
            ForEach(store.snapshot.nearbyPeers) { peer in row(peer) }
        }
        .alert(
            "加入我的设备？",
            isPresented: Binding(get: { pairing != nil }, set: { if !$0 { pairing = nil } }),
            presenting: pairing
        ) { peer in
            Button("加入我的设备") {
                store.dispatchAction("pair_peer", ["id": peer.id, "code": peer.fingerprint, "addr": peer.addr])
                onPaired()
            }
            Button("取消", role: .cancel) {}
        } message: { peer in
            Text("请在「\(peer.displayName)」上核对配对码 \(peer.fingerprint)。加入后将同步剪贴板，可互传文件并使用受支持的画面和键鼠功能。请仅添加自己的设备。")
        }
    }

    private func row(_ peer: NearbyPeerUi) -> some View {
        HStack(spacing: 12) {
            IconBadge(icon: iconForPlatformKind(peer.platformKind))
            VStack(alignment: .leading, spacing: 2) {
                Text(peer.displayName).font(.subheadline.weight(.semibold)).lineLimit(2)
                Text(peer.subtitle).font(.caption).foregroundStyle(UnbezelPalette.secondary).lineLimit(1)
            }
            Spacer(minLength: 0)
            Button("加入我的设备") { pairing = peer }
                .buttonStyle(ActionButtonStyle())
                .fixedSize()
                .disabled(!peer.canPair)
        }
    }
}

private struct AddDeviceSheet: View {
    @EnvironmentObject private var store: UnbezelStore
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    Text("在另一台设备上核对本机配对码")
                        .font(.subheadline)
                        .foregroundStyle(UnbezelPalette.secondary)
                    PairingCode(code: store.fingerprint)
                    NearbyPeers(onPaired: { dismiss() })
                }
                .padding()
            }
            .background(UnbezelPalette.surface)
            .navigationTitle("添加设备")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("关闭") { dismiss() } }
            }
        }
        .tint(unbezelCobalt)
        .presentationDetents([.medium, .large])
    }
}

private struct UpdatePlanSheet: View {
    @EnvironmentObject private var store: UnbezelStore
    @Environment(\.dismiss) private var dismiss
    let plan: UpdatePlanUi

    var body: some View {
        NavigationStack {
            ScrollView {
                Text(plan.details).frame(maxWidth: .infinity, alignment: .leading).padding()
            }
            .navigationTitle("设备更新")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("关闭") { dismiss() } }
            }
            .safeAreaInset(edge: .bottom) {
                if !plan.targets.isEmpty {
                    Button("更新 \(plan.targets.count) 台设备") {
                        store.installUpdates(plan)
                        dismiss()
                    }
                    .buttonStyle(ActionButtonStyle(primary: true))
                    .padding()
                }
            }
        }
        .tint(unbezelCobalt)
        .presentationDetents([.medium, .large])
    }
}

// MARK: - Stage

/// One screen on the stage. This device has no `key` and cannot be selected.
private struct StageScreen: Identifiable {
    let key: String?
    let name: String
    let kind: String

    var id: String { key ?? "local:\(name)" }

    var size: CGSize {
        switch kind {
        case "mobile": return CGSize(width: 44, height: 82)
        case "mac": return CGSize(width: 96, height: 64)
        default: return CGSize(width: 122, height: 78)
        }
    }
}

/// Shows which devices are connected and which one the row below acts on. Positions are arranged on
/// the desktop. This device only receives the roster, so the order carries no layout.
private struct DeviceStage: View {
    let screens: [StageScreen]
    let selectedKey: String?
    let hint: String?
    let onSelect: (String) -> Void

    var body: some View {
        VStack(spacing: 14) {
            ViewThatFits(in: .horizontal) {
                row
                ScrollView(.horizontal, showsIndicators: false) { row }
            }
            if let hint {
                Text(hint)
                    .font(.caption)
                    .foregroundStyle(UnbezelPalette.secondary)
                    .multilineTextAlignment(.center)
                    .padding(.horizontal, 16)
            }
        }
        .padding(.vertical, 18)
        .frame(maxWidth: .infinity, minHeight: 172)
        .background { backdrop }
        .clipShape(RoundedRectangle(cornerRadius: 16))
        .overlay { RoundedRectangle(cornerRadius: 16).strokeBorder(UnbezelPalette.border) }
    }

    private var row: some View {
        HStack(spacing: 4) {
            ForEach(Array(screens.enumerated()), id: \.element.id) { index, screen in
                if index > 0 {
                    Capsule().fill(Color(hex: 0xAFC0FF)).frame(width: 10, height: 3)
                }
                item(screen)
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 2)
    }

    @ViewBuilder
    private func item(_ screen: StageScreen) -> some View {
        if let key = screen.key {
            Button { onSelect(key) } label: { glass(screen, selected: key == selectedKey) }
                .buttonStyle(.plain)
                .accessibilityLabel(screen.name)
                .accessibilityAddTraits(key == selectedKey ? .isSelected : [])
        } else {
            glass(screen, selected: false)
        }
    }

    private func glass(_ screen: StageScreen, selected: Bool) -> some View {
        RoundedRectangle(cornerRadius: 8)
            .fill(LinearGradient(
                stops: [
                    .init(color: Color(hex: 0x0F2BB8), location: 0),
                    .init(color: Color(hex: 0x284EF5), location: 0.45),
                    .init(color: Color(hex: 0x8FB0FF), location: 1),
                ],
                startPoint: .topLeading,
                endPoint: .bottomTrailing
            ))
            .overlay(alignment: .bottomLeading) {
                Text(screen.name)
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(.white)
                    .lineLimit(1)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 5)
            }
            .overlay { RoundedRectangle(cornerRadius: 8).strokeBorder(Color(hex: 0x171B26), lineWidth: 3) }
            .frame(width: screen.size.width, height: screen.size.height)
            .shadow(color: Color(hex: 0x0F172A).opacity(0.2), radius: 6, y: 4)
            .padding(4)
            .overlay {
                if selected { RoundedRectangle(cornerRadius: 12).strokeBorder(unbezelCobalt, lineWidth: 2) }
            }
    }

    /// The desktop canvas: a light dot grid with a cobalt glow in the middle.
    private var backdrop: some View {
        Canvas { context, size in
            let step: CGFloat = 18
            var dots = Path()
            for y in stride(from: step / 2, to: size.height, by: step) {
                for x in stride(from: step / 2, to: size.width, by: step) {
                    dots.addEllipse(in: CGRect(x: x - 1, y: y - 1, width: 2, height: 2))
                }
            }
            context.fill(dots, with: .color(Color(hex: 0xC9D2E6)))
            context.fill(Path(CGRect(origin: .zero, size: size)), with: .radialGradient(
                Gradient(colors: [unbezelCobalt.opacity(0.18), unbezelCobalt.opacity(0)]),
                center: CGPoint(x: size.width / 2, y: size.height * 0.55),
                startRadius: 0,
                endRadius: size.width * 0.45
            ))
        }
        .background(UnbezelPalette.page)
        .accessibilityHidden(true)
    }
}
