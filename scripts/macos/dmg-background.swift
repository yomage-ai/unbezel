// Draw only the artwork. Finder supplies the draggable icons and filenames.
import AppKit

let output = URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true)
let logo = NSImage(contentsOfFile: "assets/brand/png/horizontal.png")!
let canvas = NSRect(x: 0, y: 0, width: 640, height: 360)

func color(_ rgb: Int, _ alpha: CGFloat = 1) -> NSColor {
    NSColor(
        srgbRed: CGFloat(rgb >> 16) / 255, green: CGFloat((rgb >> 8) & 255) / 255,
        blue: CGFloat(rgb & 255) / 255, alpha: alpha)
}

func drawBackground() {
    NSGradient(colors: [color(0xE9EEFF), color(0xF7F9FC), .white])!
        .draw(in: canvas, relativeCenterPosition: .zero)
    for y in stride(from: 37, through: 323, by: 22) {
        let opacity = 0.42 * (1 - abs(CGFloat(y) - 180) / 154)
        color(0x93A5CC, opacity).setFill()
        for x in stride(from: 12, through: 628, by: 22) {
            NSBezierPath(ovalIn: NSRect(x: CGFloat(x) - 1, y: CGFloat(y) - 1, width: 2, height: 2)).fill()
        }
    }
    let height = 160 * logo.size.height / logo.size.width
    logo.draw(
        in: NSRect(x: 240, y: 47 - height / 2, width: 160, height: height),
        from: .zero, operation: .sourceOver, fraction: 1, respectFlipped: true, hints: nil)

    let panels = NSBezierPath()
    for x: CGFloat in [168, 472] {
        color(0xCEDBFA).setFill()
        NSRect(x: x - 22, y: 246, width: 44, height: 21).fill()
        color(0xB6C9F0).setFill()
        NSBezierPath(
            roundedRect: NSRect(x: x - 40, y: 265, width: 80, height: 4),
            xRadius: 2, yRadius: 2
        ).fill()
        panels.appendRoundedRect(
            NSRect(x: x - 115, y: 95, width: 230, height: 158),
            xRadius: 15, yRadius: 15)
    }
    NSGradient(starting: .white, ending: color(0xE1EBFF))!.draw(in: panels, angle: 90)
    color(0xB9CCF3).setStroke()
    panels.lineWidth = 3
    panels.stroke()

    NSGraphicsContext.saveGraphicsState()
    panels.addClip()
    color(0x7F9DFA, 0.21).setStroke()
    for i in 0..<18 {
        let t = CGFloat(i)
        let wave = NSBezierPath()
        wave.move(to: NSPoint(x: 35, y: 146 + 3 * t))
        wave.curve(
            to: NSPoint(x: 324, y: 192 + 3 * t),
            controlPoint1: NSPoint(x: 175, y: 289 - 2 * t),
            controlPoint2: NSPoint(x: 220, y: 154 + 5 * t))
        wave.curve(
            to: NSPoint(x: 610, y: 114 + 5 * t),
            controlPoint1: NSPoint(x: 428, y: 230 + t),
            controlPoint2: NSPoint(x: 500, y: 266 - 4 * t))
        wave.lineWidth = 0.8
        wave.stroke()
    }
    NSGraphicsContext.restoreGraphicsState()

    color(0xE6EDFF).setFill()
    NSBezierPath(
        roundedRect: NSRect(x: 230, y: 159, width: 172, height: 18),
        xRadius: 9, yRadius: 9
    ).fill()
    let blue = color(0x284EF5)
    let shaft = NSBezierPath(
        roundedRect: NSRect(x: 239, y: 165.75, width: 156, height: 4.5),
        xRadius: 2.25, yRadius: 2.25)
    NSGradient(starting: blue.withAlphaComponent(0.12), ending: blue)!.draw(in: shaft, angle: 0)
    blue.setStroke()
    let arrow = NSBezierPath()
    arrow.move(to: NSPoint(x: 381, y: 155))
    arrow.line(to: NSPoint(x: 395, y: 168))
    arrow.line(to: NSPoint(x: 381, y: 181))
    arrow.lineWidth = 4.5
    arrow.lineJoinStyle = .round
    arrow.lineCapStyle = .round
    arrow.stroke()

    let tip = NSAttributedString(
        string: "将 Unbezel 拖到「应用程序」文件夹即可安装",
        attributes: [
            .font: NSFont.systemFont(ofSize: 16, weight: .medium),
            .foregroundColor: color(0x344058),
        ])
    tip.draw(at: NSPoint(x: (canvas.width - tip.size().width) / 2, y: 317 - tip.size().height / 2))
}

// dmgbuild combines the two PNGs into one multi-resolution TIFF with tiffutil.
for scale in [1, 2] {
    let bitmap = NSBitmapImageRep(
        bitmapDataPlanes: nil, pixelsWide: Int(canvas.width) * scale,
        pixelsHigh: Int(canvas.height) * scale, bitsPerSample: 8,
        samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
        colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    bitmap.size = canvas.size
    let context = NSGraphicsContext(bitmapImageRep: bitmap)!.cgContext
    context.translateBy(x: 0, y: canvas.height)
    context.scaleBy(x: 1, y: -1)
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(cgContext: context, flipped: true)
    NSGraphicsContext.current?.imageInterpolation = .high
    drawBackground()
    NSGraphicsContext.restoreGraphicsState()
    let filename = scale == 1 ? "background.png" : "background@2x.png"
    try bitmap.representation(using: .png, properties: [:])!.write(
        to: output.appendingPathComponent(filename))
}
