import SwiftUI

extension Color {
    init(hex: UInt32) {
        self.init(
            .sRGB,
            red: Double((hex >> 16) & 0xFF) / 255,
            green: Double((hex >> 8) & 0xFF) / 255,
            blue: Double(hex & 0xFF) / 255,
            opacity: 1
        )
    }
}

let unbezelCobalt = Color(hex: 0x284EF5)

/// Same values as `unbezel_theme` on the desktop, which is light in every system appearance.
enum UnbezelPalette {
    static let wash = Color(hex: 0xE9EEFF)
    static let page = Color(hex: 0xF7F9FC)
    static let surface = Color.white
    static let muted = Color(hex: 0xF0F3F9)
    static let ink = Color(hex: 0x14161C)
    static let secondary = Color(hex: 0x667085)
    static let border = Color(hex: 0xE5E9F0)
    static let borderStrong = Color(hex: 0xD0D5DD)
    static let ok = Color(hex: 0x067647)
    static let okSoft = Color(hex: 0xECFDF3)
    static let warn = Color(hex: 0x93370D)
    static let warnSoft = Color(hex: 0xFFFAEB)
    static let error = Color(hex: 0xD92D20)
}

/// The remote screen is the one dark surface, like the desktop's remote window stage.
enum StagePalette {
    static let background = Color(hex: 0x131722)
    static let control = Color(hex: 0x1E2534)
    static let border = Color(hex: 0x2F384E)
    static let muted = Color(hex: 0x94A3B8)
    static let ok = Color(hex: 0x6CE9A6)
    static let warn = Color(hex: 0xFEC84B)
}

func iconForPlatformKind(_ kind: String) -> String {
    switch kind {
    case "windows": return "desktopcomputer"
    case "mac": return "laptopcomputer"
    case "mobile": return "iphone"
    default: return "server.rack"
    }
}

/// `hashValue` changes on every launch. This one does not, and matches Android's `hashCode`.
func stableHash(_ text: String) -> Int {
    Int(text.utf16.reduce(Int32(0)) { $0 &* 31 &+ Int32($1) })
}

private struct UnbezelCard: ViewModifier {
    let fill: Color
    let border: Color

    func body(content: Content) -> some View {
        content
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(14)
            .background(fill, in: RoundedRectangle(cornerRadius: 16))
            .overlay { RoundedRectangle(cornerRadius: 16).strokeBorder(border) }
            .shadow(color: Color(hex: 0x0F172A).opacity(0.06), radius: 7, y: 4)
    }
}

extension View {
    func unbezelCard(fill: Color = UnbezelPalette.surface, border: Color = UnbezelPalette.border) -> some View {
        modifier(UnbezelCard(fill: fill, border: border))
    }
}

/// The one main action of a card, or a neutral action beside it.
struct ActionButtonStyle: ButtonStyle {
    var primary = false

    func makeBody(configuration: Configuration) -> some View {
        Face(configuration: configuration, primary: primary)
    }

    private struct Face: View {
        let configuration: ButtonStyleConfiguration
        let primary: Bool
        @Environment(\.isEnabled) private var isEnabled

        var body: some View {
            configuration.label
                .font(.subheadline.weight(.semibold))
                .lineLimit(1)
                .minimumScaleFactor(0.8)
                .padding(.horizontal, 10)
                .frame(maxWidth: .infinity, minHeight: 46)
                .foregroundStyle(primary ? Color.white : UnbezelPalette.ink)
                .background(primary ? unbezelCobalt : UnbezelPalette.surface, in: RoundedRectangle(cornerRadius: 10))
                .overlay {
                    if !primary { RoundedRectangle(cornerRadius: 10).strokeBorder(UnbezelPalette.borderStrong) }
                }
                .contentShape(Rectangle())
                .opacity(isEnabled ? (configuration.isPressed ? 0.75 : 1) : 0.45)
        }
    }
}

struct IconBadge: View {
    let icon: String
    var tint = unbezelCobalt
    var fill = UnbezelPalette.wash

    var body: some View {
        Image(systemName: icon)
            .font(.system(size: 17, weight: .medium))
            .foregroundStyle(tint)
            .frame(width: 36, height: 36)
            .background(fill, in: RoundedRectangle(cornerRadius: 10))
            .accessibilityHidden(true)
    }
}

// MARK: - Table paper

/// Warm paper colours of the desktop's full-screen table.
enum TablePaper {
    static let bar = Color(hex: 0xFFFDF8)
    static let floating = Color(hex: 0xFFFEFA)
    static let edge = Color(hex: 0xE5DDCB)
    static let ink = Color(hex: 0x2B271D)
    static let muted = Color(hex: 0x6F6A62)
    static let shadow = Color(hex: 0x3A2914)
}

/// Paper with light falling in from the upper left, as in `paint_full_tabletop_backdrop`.
struct TablePaperBackground: View {
    var body: some View {
        LinearGradient(
            stops: [
                .init(color: Color(hex: 0xEAE6DC), location: 0),
                .init(color: Color(hex: 0xF7F4EC), location: 0.34),
                .init(color: Color(hex: 0xF2EFE7), location: 0.68),
                .init(color: Color(hex: 0xE8E4DA), location: 1),
            ],
            startPoint: .topLeading,
            endPoint: .bottomTrailing
        )
        .overlay {
            RadialGradient(
                colors: [Color(hex: 0xFFFDF7).opacity(0.72), Color(hex: 0xFFFDF7).opacity(0)],
                center: UnitPoint(x: 0.25, y: 0.12),
                startRadius: 0,
                endRadius: 480
            )
        }
        .ignoresSafeArea()
    }
}

extension View {
    /// A control floating above the table.
    func paperCapsule() -> some View {
        background(TablePaper.floating, in: Capsule())
            .overlay { Capsule().strokeBorder(TablePaper.edge) }
            .shadow(color: TablePaper.shadow.opacity(0.14), radius: 7, y: 4)
    }
}
