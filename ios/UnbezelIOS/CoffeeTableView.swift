import PhotosUI
import SwiftUI
import UIKit
import UniformTypeIdentifiers

struct CoffeeTableView: View {
    @EnvironmentObject private var store: UnbezelStore
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.openURL) private var openURL
    @Environment(\.horizontalSizeClass) private var sizeClass
    @State private var visible = false
    @State private var spatial = UIDevice.current.userInterfaceIdiom == .pad
    @State private var selecting = false
    @State private var selected: Set<String> = []
    @State private var viewing: Viewing?
    @State private var opening: OpenRequest?
    @State private var menuCard: TableCardUi?
    @State private var recall: TableCardUi?
    @State private var removal: TablePartyUi?
    @State private var creating = false
    @State private var newName = ""
    @State private var writingNote = false
    @State private var note = ""
    @State private var pickingFiles = false
    @State private var pickingPhotos = false
    @State private var photos: [PhotosPickerItem] = []
    /// The table that was open when a picker was shown. Switching tables must not redirect it.
    @State private var target = ""

    private struct Viewing: Identifiable { let id: String }

    private var table: CoffeeTableUiSnapshot { store.snapshot.table }
    private var circle: String { table.activeCircleId }
    private var unread: Int { table.circles.first { $0.id == circle }?.unread ?? 0 }
    private var chosen: [TableCardUi] { table.cards.filter { selected.contains($0.key) } }

    var body: some View {
        dialogs
            .fullScreenCover(item: $viewing) { TableCardViewer(key: $0.id).environmentObject(store) }
            .modifier(OpensTableFiles(cards: table.cards, request: $opening))
            .sheet(isPresented: $writingNote) { noteSheet }
            .fileImporter(
                isPresented: $pickingFiles,
                allowedContentTypes: [.item],
                allowsMultipleSelection: true
            ) { result in
                guard case .success(let urls) = result else { return }
                store.postTableFiles(urls, circle: target)
            }
            .photosPicker(
                isPresented: $pickingPhotos,
                selection: $photos,
                maxSelectionCount: 100,
                selectionBehavior: .ordered,
                matching: .any(of: [.images, .videos])
            )
            .onChange(of: photos) { items in
                guard !items.isEmpty else { return }
                photos = []
                store.postTablePhotos(items, circle: target)
            }
            .task(id: table.message) {
                guard !table.message.isEmpty else { return }
                try? await Task.sleep(nanoseconds: 4_000_000_000)
                guard !Task.isCancelled else { return }
                store.dispatchAction("table_set_message", ["message": ""])
            }
            // Seen on this device means shown in this view. "New" marks stay until the user leaves.
            .onAppear {
                visible = true
                markSeen()
                store.dispatchAction("table_refresh")
            }
            .onDisappear {
                visible = false
                finishViewing(circle)
            }
            .onChange(of: unread) { _ in markSeen() }
            .onChange(of: scenePhase) { _ in markSeen() }
            .onChange(of: circle) { [circle] _ in
                finishViewing(circle)
                reset()
                markSeen()
            }
            .onChange(of: table.cards.filter(\.selectable).map(\.key)) { keys in
                selected.formIntersection(keys)
                if keys.isEmpty { selecting = false }
            }
    }

    // MARK: Actions

    private func markSeen() {
        guard visible, scenePhase == .active, unread > 0 else { return }
        store.dispatchAction("table_mark_seen", ["circle": circle, "done": false])
    }

    private func finishViewing(_ circle: String) {
        guard !circle.isEmpty else { return }
        store.dispatchAction("table_mark_seen", ["circle": circle, "done": true])
    }

    /// A draft or selection made for one table must never reach another.
    private func reset() {
        stopSelecting()
        viewing = nil
        opening = nil
        menuCard = nil
        recall = nil
        removal = nil
        writingNote = false
        note = ""
    }

    private func stopSelecting() {
        selecting = false
        selected.removeAll()
    }

    private func tap(_ card: TableCardUi) {
        guard selecting else { return viewing = Viewing(id: card.key) }
        guard card.selectable else { return }
        if !selected.insert(card.key).inserted { selected.remove(card.key) }
    }

    private func primary(_ card: TableCardUi) {
        if card.kind == "link" {
            if let url = URL(string: card.link) { openURL(url) }
        } else if card.isText {
            store.copyTableText(card)
        } else if card.kind == "file" {
            // Opening your own file first unpacks the local original, then continues.
            if card.mine || !card.files.isEmpty { opening = OpenRequest(key: card.key) }
            store.takeTableCard(card)
        } else if card.mine || !card.files.isEmpty {
            viewing = Viewing(id: card.key)
        } else {
            store.takeTableCard(card)
        }
    }

    // MARK: Layout

    private var content: some View {
        Group {
            if !table.ready || (table.cards.isEmpty && table.uploads.isEmpty) {
                empty
            } else if spatial {
                TableSpaceView(
                    cards: table.cards,
                    canDrag: !selecting,
                    onMenu: { menuCard = $0 },
                    onMove: { card, point in
                        store.dispatchAction("table_move_card", [
                            "circle": card.circle, "key": card.key, "x": point.x, "y": point.y,
                        ])
                    },
                    tile: { tile($0) }
                )
            } else {
                grid
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .safeAreaInset(edge: .top, spacing: 0) {
            VStack(spacing: 0) {
                header
                status
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            if table.ready { dock }
        }
        .background { TablePaperBackground() }
        // The floating header replaces the bar. A wide layout keeps it for the sidebar button.
        .toolbar(sizeClass == .regular ? .visible : .hidden, for: .navigationBar)
        .toolbarBackground(.hidden, for: .navigationBar)
        .navigationBarTitleDisplayMode(.inline)
    }

    private var header: some View {
        HStack(spacing: 8) {
            if selecting {
                Text("已选择 \(selected.count) 项")
                    .font(.subheadline.weight(.semibold))
                    .padding(.horizontal, 18)
                    .frame(minHeight: 46)
                    .paperCapsule()
                Spacer(minLength: 0)
                Button(action: stopSelecting) {
                    Text("取消")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(unbezelCobalt)
                        .padding(.horizontal, 18)
                        .frame(minHeight: 46)
                        .contentShape(Capsule())
                        .paperCapsule()
                }
                .buttonStyle(.plain)
            } else {
                tableName
                Spacer(minLength: 0)
                if table.ready {
                    members.fixedSize()
                    options.fixedSize()
                }
            }
        }
        .foregroundStyle(TablePaper.ink)
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
    }

    @ViewBuilder
    private var tableName: some View {
        if table.canSwitchCircle {
            Menu {
                ForEach(table.circles) { item in
                    Button(item.unread > 0 ? "\(item.title)（\(item.unread) 项新内容）" : item.title) {
                        store.dispatchAction("table_select_circle", ["circle_id": item.id])
                    }
                }
            } label: {
                HStack(spacing: 6) {
                    Text(table.activeCircleTitle).font(.headline).lineLimit(1)
                    if table.unreadTotal > unread {
                        Circle().fill(unbezelCobalt).frame(width: 8, height: 8)
                            .accessibilityLabel("其他茶几有新内容")
                    }
                    Image(systemName: "chevron.down").font(.caption.weight(.semibold)).foregroundStyle(TablePaper.muted)
                }
                .foregroundStyle(TablePaper.ink)
                .padding(.horizontal, 16)
                .frame(minHeight: 46)
                .paperCapsule()
            }
        } else {
            Text(table.activeCircleTitle)
                .font(.headline)
                .lineLimit(1)
                .padding(.horizontal, 18)
                .frame(minHeight: 46)
                .paperCapsule()
        }
    }

    private var members: some View {
        HStack(spacing: 0) {
            Menu { memberItems } label: {
                HStack(spacing: -8) {
                    ForEach(table.members.prefix(3)) { member in avatar(member) }
                    if table.members.count > 3 {
                        avatar("+\(table.members.count - 3)", TablePaper.muted)
                    }
                }
                .padding(.leading, 10)
                .padding(.trailing, table.manages ? 2 : 10)
                .frame(minHeight: 46)
                .contentShape(Rectangle())
            }
            .accessibilityLabel("\(table.members.count) 位成员")
            if table.manages {
                Menu { inviteItems } label: {
                    Image(systemName: "plus")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(TablePaper.ink)
                        .frame(width: 40, height: 46)
                        .contentShape(Rectangle())
                }
                .accessibilityLabel("邀请附近的人")
            }
        }
        .paperCapsule()
    }

    private static let avatarColors: [Color] = [
        Color(hex: 0xC2410C), Color(hex: 0x067647), Color(hex: 0x7A4E7E), Color(hex: 0x93370D), Color(hex: 0x1E6A8D),
    ]

    private func avatar(_ member: TablePartyUi) -> some View {
        let count = Self.avatarColors.count
        let index = (stableHash(member.id) % count + count) % count
        let initial = member.label.trimmingCharacters(in: .whitespaces).prefix(1)
        return avatar(
            member.mine ? "我" : (initial.isEmpty ? "?" : String(initial)),
            member.mine ? unbezelCobalt : Self.avatarColors[index]
        )
    }

    private func avatar(_ text: String, _ color: Color) -> some View {
        Text(text)
            .font(.system(size: 11, weight: .semibold))
            .foregroundStyle(.white)
            .frame(width: 24, height: 24)
            .background(color, in: Circle())
            .padding(2)
            .background(TablePaper.floating, in: Circle())
    }

    private var empty: some View {
        VStack(spacing: 10) {
            Image(systemName: "cup.and.saucer").font(.system(size: 40)).foregroundStyle(unbezelCobalt)
            Text(table.emptyTitle).font(.headline)
            Text(table.emptySubtitle).font(.subheadline).foregroundStyle(TablePaper.muted)
            if table.ready {
                audienceHint
            } else {
                Button("新建茶几") { creating = true }
                    .buttonStyle(ActionButtonStyle(primary: true))
                    .frame(maxWidth: 180)
            }
        }
        .foregroundStyle(TablePaper.ink)
        .multilineTextAlignment(.center)
        .padding(32)
    }

    private var audienceHint: some View {
        Text(table.footerHint)
            .font(.caption)
            .foregroundStyle(TablePaper.muted)
            .multilineTextAlignment(.center)
            .frame(maxWidth: .infinity)
    }

    private func tile(_ card: TableCardUi) -> some View {
        TableCardTile(
            card: card,
            preview: store.tablePreviews[card.key],
            selecting: selecting,
            selected: selected.contains(card.key),
            onTap: { tap(card) },
            onPrimary: { primary(card) }
        )
    }

    private var grid: some View {
        ScrollView {
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 145, maximum: 230), spacing: 16)], spacing: 20) {
                ForEach(table.uploads) { TableUploadTile(upload: $0) }
                ForEach(table.cards) { card in
                    tile(card).contextMenu {
                        Section {
                            cardMenu(card)
                            if !card.files.isEmpty { ShareLink(items: card.fileURLs) }
                        } header: {
                            Text(card.metaText)
                        }
                    }
                }
            }
            .padding(16)
            audienceHint.padding([.horizontal, .bottom], 16)
        }
        .refreshable { store.dispatchAction("table_refresh") }
    }

    @ViewBuilder
    private var status: some View {
        let upload = spatial ? table.uploads.first.map { "\($0.statusText) \($0.name)" } : nil
        if let text = table.message.isEmpty ? upload : table.message {
            Text(text)
                .font(.footnote)
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .background(.regularMaterial, in: Capsule())
                .shadow(color: .black.opacity(0.15), radius: 6, y: 2)
                .padding(.horizontal)
                .allowsHitTesting(false)
        }
    }

    private var dock: some View {
        HStack(spacing: 4) {
            if selecting {
                selectionActions
            } else {
                // Arranging moves the cards for everyone, so it is offered only where that shows.
                if spatial {
                    Button { store.dispatchAction("table_arrange", ["circle": circle]) } label: {
                        dockLabel("整理", "square.grid.2x2")
                    }
                }
                Button { writingNote = true } label: { dockLabel("便签", "note.text") }
                Button { target = circle; pickingPhotos = true } label: { dockLabel("照片", "photo") }
                Button { target = circle; pickingFiles = true } label: { dockLabel("放文件", "folder", primary: true) }
            }
        }
        .buttonStyle(.plain)
        .dynamicTypeSize(...DynamicTypeSize.xxLarge)
        .padding(4)
        .paperCapsule()
        .frame(maxWidth: 480)
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }

    @ViewBuilder
    private var selectionActions: some View {
        let missing = chosen.filter { $0.files.isEmpty && $0.fraction == nil }
        let shareable = !chosen.isEmpty && !chosen.contains { $0.files.isEmpty }
        ShareLink(items: chosen.flatMap(\.fileURLs)) { dockLabel("分享", "square.and.arrow.up") }
            .disabled(!shareable)
            .opacity(shareable ? 1 : 0.5)
        Button {
            for card in missing { store.takeTableCard(card) }
            stopSelecting()
        } label: { dockLabel("下载（\(missing.count)）", "arrow.down", primary: true) }
            .disabled(missing.isEmpty)
            .opacity(missing.isEmpty ? 0.5 : 1)
    }

    private func dockLabel(_ title: String, _ icon: String, primary: Bool = false) -> some View {
        HStack(spacing: 5) {
            Image(systemName: icon)
            Text(title)
        }
        .font(.subheadline.weight(.semibold))
        .lineLimit(1)
        .minimumScaleFactor(0.7)
        .foregroundStyle(primary ? Color.white : TablePaper.ink)
        .padding(.horizontal, 6)
        .frame(maxWidth: .infinity, minHeight: 46)
        .background(primary ? unbezelCobalt : Color.clear, in: Capsule())
        .contentShape(Capsule())
    }

    // MARK: Menus and dialogs

    @ViewBuilder
    private func cardMenu(_ card: TableCardUi) -> some View {
        if card.kind == "link", let url = URL(string: card.link) {
            Button("打开链接", systemImage: "safari") { openURL(url) }
        }
        if !card.isText, !card.offline, card.fraction == nil {
            Button(card.primaryActionLabel, systemImage: card.primaryIcon) { primary(card) }
        }
        Button(card.isText ? "复制" : "复制文件名", systemImage: "doc.on.doc") { store.copyTableText(card) }
        if card.selectable {
            Button("多选", systemImage: "checkmark.circle") { selected = [card.key]; selecting = true }
        }
        if card.mine {
            Button("撤回", systemImage: "arrow.uturn.backward", role: .destructive) { recall = card }
        }
    }

    @ViewBuilder
    private var inviteItems: some View {
        if table.inviteCandidates.isEmpty { Text("附近没有可邀请的设备") }
        ForEach(table.inviteCandidates) { device in
            Button(device.label) {
                store.dispatchAction("table_invite", [
                    "circle": circle, "code": device.fingerprint, "addr": device.addr,
                ])
            }
        }
    }

    @ViewBuilder
    private var memberItems: some View {
        ForEach(table.members) { member in
            if member.canRemove {
                Button(member.displayLabel, role: .destructive) { removal = member }
            } else {
                Text(member.displayLabel)
            }
        }
    }

    private var options: some View {
        Menu {
            Picker("视图", selection: $spatial) {
                Label("网格视图", systemImage: "square.grid.2x2").tag(false)
                Label("空间视图", systemImage: "square.stack.3d.up").tag(true)
            }
            if table.cards.contains(where: \.selectable) {
                Button("多选", systemImage: "checkmark.circle") { selected.removeAll(); selecting = true }
            }
            Button("刷新", systemImage: "arrow.clockwise") { store.dispatchAction("table_refresh") }
            Button("新建茶几", systemImage: "plus") { creating = true }
            if let mine = table.members.first(where: \.mine) {
                Divider()
                Button(table.manages ? "解散茶几" : "退出茶几", role: .destructive) { removal = mine }
            }
        } label: {
            Image(systemName: "ellipsis")
                .foregroundStyle(TablePaper.ink)
                .frame(width: 46, height: 46)
                .contentShape(Circle())
                .paperCapsule()
        }
        .accessibilityLabel("茶几选项")
    }

    private var dialogs: some View {
        content
            .alert("新建茶几", isPresented: $creating) {
                TextField("茶几名称", text: $newName)
                Button("取消", role: .cancel) { newName = "" }
                Button("创建") {
                    store.dispatchAction("table_create", ["name": newName])
                    newName = ""
                }
                .disabled(newName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            } message: { Text("先在自己的设备间共享，之后可邀请其他人。") }
            .confirmationDialog(
                menuCard?.name ?? "", isPresented: present($menuCard), titleVisibility: .visible, presenting: menuCard
            ) { card in
                // Dialogs only show plain buttons, so sharing goes through the card's own page.
                Button("查看") { viewing = Viewing(id: card.key) }
                cardMenu(card)
            } message: { card in
                Text(card.metaText)
            }
            .confirmationDialog(
                removalTitle, isPresented: present($removal), titleVisibility: .visible, presenting: removal
            ) { member in
                Button(removalTitle, role: .destructive) {
                    store.dispatchAction("table_leave_party", ["circle": member.circle, "party": member.id])
                }
            } message: { member in
                Text(member.id == member.circle
                    ? "所有成员将失去访问权。已下载的文件会保留。"
                    : "这会影响该成员的所有个人设备。已下载的文件会保留。")
            }
            .confirmationDialog(
                "撤回这条内容？", isPresented: present($recall), titleVisibility: .visible, presenting: recall
            ) { card in
                Button("撤回", role: .destructive) {
                    store.dispatchAction("table_recall_card", ["circle": card.circle, "key": card.key])
                }
            }
    }

    private func present<Item>(_ item: Binding<Item?>) -> Binding<Bool> {
        Binding(get: { item.wrappedValue != nil }, set: { if !$0 { item.wrappedValue = nil } })
    }

    private var removalTitle: String {
        guard let member = removal else { return "" }
        if member.mine { return table.manages ? "解散茶几" : "退出茶几" }
        return "移出「\(member.label)」"
    }

    /// Closing the sheet keeps the draft. It is dropped only after posting or switching tables.
    private var noteSheet: some View {
        NavigationStack {
            TextEditor(text: $note)
                .padding(.horizontal, 12)
                .overlay(alignment: .topLeading) {
                    if note.isEmpty {
                        Text("输入或粘贴文字、链接")
                            .foregroundStyle(.tertiary)
                            .padding(.horizontal, 17)
                            .padding(.vertical, 8)
                            .allowsHitTesting(false)
                    }
                }
                .navigationTitle(table.activeCircleTitle)
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) { Button("取消") { writingNote = false } }
                    ToolbarItem(placement: .confirmationAction) {
                        Button("放到茶几") {
                            let posted = store.dispatchAction("table_post_note", [
                                "circle": circle, "text": note, "request_id": UUID().uuidString,
                            ])
                            if posted {
                                note = ""
                                writingNote = false
                            }
                        }
                        .disabled(note.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }
        }
        .tint(unbezelCobalt)
        .presentationDetents([.medium, .large])
    }
}
