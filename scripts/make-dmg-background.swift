// Draws the DMG window background: assets/dmg/background.png (660x400) and
// background@2x.png. Run from the repo root: swift scripts/make-dmg-background.swift
// The icon spots below must match the positions in scripts/bundle-macos.sh.
import AppKit

let W: CGFloat = 660, H: CGFloat = 400
let appSpot = CGPoint(x: 180, y: 200)   // icon centers, top-left origin (Finder coordinates)
let appsSpot = CGPoint(x: 480, y: 200)
let accent = NSColor(srgbRed: 0x4A / 255, green: 0x8C / 255, blue: 0xF0 / 255, alpha: 1)

func render(scale: CGFloat, to path: String) {
    let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(W * scale), pixelsHigh: Int(H * scale),
                               bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                               colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    rep.size = NSSize(width: W, height: H)
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    // Flip so y grows downward like Finder's icon coordinates.
    let ctx = NSGraphicsContext.current!.cgContext
    ctx.translateBy(x: 0, y: H)
    ctx.scaleBy(x: 1, y: -1)

    // Soft light gradient, a faint blue glow at the top.
    NSGradient(colors: [NSColor(white: 0.985, alpha: 1), NSColor(srgbRed: 0.93, green: 0.95, blue: 0.985, alpha: 1)])!
        .draw(in: NSRect(x: 0, y: 0, width: W, height: H), angle: 90)
    NSGradient(colors: [accent.withAlphaComponent(0.10), accent.withAlphaComponent(0)])!
        .draw(fromCenter: NSPoint(x: W / 2, y: -40), radius: 0, toCenter: NSPoint(x: W / 2, y: -40), radius: 360, options: [])

    // Soft round "wells" behind the two icons.
    for c in [appSpot, appsSpot] {
        let r: CGFloat = 86
        let well = NSBezierPath(ovalIn: NSRect(x: c.x - r, y: c.y - r - 6, width: r * 2, height: r * 2))
        NSColor.white.withAlphaComponent(0.75).setFill()
        well.fill()
        NSColor(white: 0, alpha: 0.05).setStroke()
        well.lineWidth = 1
        well.stroke()
    }

    // Arrow from the app to Applications: dotted shaft and a rounded head.
    let y = appSpot.y - 6
    let x0 = appSpot.x + 96, x1 = appsSpot.x - 104
    let shaft = NSBezierPath()
    shaft.move(to: NSPoint(x: x0, y: y))
    shaft.line(to: NSPoint(x: x1 - 6, y: y))
    shaft.lineWidth = 4
    shaft.lineCapStyle = .round
    shaft.setLineDash([0.1, 11], count: 2, phase: 0)
    accent.withAlphaComponent(0.85).setStroke()
    shaft.stroke()
    let head = NSBezierPath()
    head.move(to: NSPoint(x: x1 - 12, y: y - 11))
    head.line(to: NSPoint(x: x1, y: y))
    head.line(to: NSPoint(x: x1 - 12, y: y + 11))
    head.lineWidth = 4
    head.lineCapStyle = .round
    head.lineJoinStyle = .round
    head.stroke()

    // Title and hint (drawn unflipped so the text is upright).
    ctx.saveGState()
    ctx.translateBy(x: 0, y: H)
    ctx.scaleBy(x: 1, y: -1)
    func text(_ s: String, size: CGFloat, weight: NSFont.Weight, color: NSColor, top: CGFloat) {
        let style = NSMutableParagraphStyle()
        style.alignment = .center
        let attrs: [NSAttributedString.Key: Any] = [.font: NSFont.systemFont(ofSize: size, weight: weight),
                                                    .foregroundColor: color, .paragraphStyle: style]
        let h = (s as NSString).size(withAttributes: attrs).height
        (s as NSString).draw(in: NSRect(x: 0, y: H - top - h, width: W, height: h), withAttributes: attrs)
    }
    text("Local KVM", size: 26, weight: .semibold, color: NSColor(white: 0.12, alpha: 1), top: 30)
    text("One mouse and keyboard for your Mac and PC", size: 13, weight: .regular, color: NSColor(white: 0.45, alpha: 1), top: 66)
    text("Drag Local KVM to Applications to install", size: 13, weight: .medium, color: NSColor(white: 0.40, alpha: 1), top: 348)
    ctx.restoreGState()

    NSGraphicsContext.restoreGraphicsState()
    try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: path))
}

try! FileManager.default.createDirectory(atPath: "assets/dmg", withIntermediateDirectories: true)
render(scale: 1, to: "assets/dmg/background.png")
render(scale: 2, to: "assets/dmg/background@2x.png")
print("wrote assets/dmg/background.png and background@2x.png")
