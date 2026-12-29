import SwiftUI

/// The desktop's workspaces, in the same order and with the same names.
enum AppSection: String, CaseIterable, Identifiable {
    case devices = "工作空间"
    case table = "共享茶几"
    case transfers = "传输记录"

    var id: String { rawValue }

    var icon: String {
        switch self {
        case .devices: return "display"
        case .table: return "square.stack.3d.up"
        case .transfers: return "tray"
        }
    }
}

struct MainTabBar: View {
    @Binding var selection: AppSection
    let onPaper: Bool
    let badge: (AppSection) -> Int

    var body: some View {
        HStack(spacing: 6) {
            ForEach(AppSection.allCases) { section in item(section) }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .dynamicTypeSize(...DynamicTypeSize.xxLarge)
        .background(onPaper ? TablePaper.bar : UnbezelPalette.surface)
        .overlay(alignment: .top) {
            Rectangle().fill(onPaper ? TablePaper.edge : UnbezelPalette.border).frame(height: 1)
        }
    }

    private func item(_ section: AppSection) -> some View {
        let selected = section == selection
        let count = badge(section)
        return Button { selection = section } label: {
            HStack(spacing: 6) {
                Image(systemName: section.icon)
                    .overlay(alignment: .topTrailing) {
                        if count > 0 {
                            Text(count > 99 ? "99+" : "\(count)")
                                .font(.system(size: 10, weight: .semibold))
                                .foregroundStyle(.white)
                                .padding(.horizontal, 5)
                                .padding(.vertical, 1)
                                .background(unbezelCobalt, in: Capsule())
                                .fixedSize()
                                .offset(x: 10, y: -8)
                        }
                    }
                Text(section.rawValue).lineLimit(1).minimumScaleFactor(0.8)
            }
            .font(.subheadline.weight(.semibold))
            .foregroundStyle(selected ? Color.white : UnbezelPalette.secondary)
            .frame(maxWidth: .infinity, minHeight: 46)
            .background(selected ? unbezelCobalt : Color.clear, in: RoundedRectangle(cornerRadius: 14))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(section.rawValue)
        .accessibilityValue(count > 0 ? "\(count) 项" : "")
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}
