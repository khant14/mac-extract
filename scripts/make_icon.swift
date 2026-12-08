// Draws the Zipwell app icon at 1024 px: a blue zip pouch, partly unzipped, with
// light and files showing through the opening and a metal pull tab.
// Usage: swift scripts/make_icon.swift out.png
import AppKit

let size: CGFloat = 1024
let out = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "icon.png"

let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(size), pixelsHigh: Int(size),
                           bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                           colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
let cg = NSGraphicsContext.current!.cgContext

func rgb(_ hex: UInt32, _ a: CGFloat = 1) -> NSColor {
    NSColor(srgbRed: CGFloat(hex >> 16 & 255) / 255, green: CGFloat(hex >> 8 & 255) / 255,
            blue: CGFloat(hex & 255) / 255, alpha: a)
}
func withState(_ f: () -> Void) { NSGraphicsContext.saveGraphicsState(); f(); NSGraphicsContext.restoreGraphicsState() }
func shadow(_ blur: CGFloat, _ dy: CGFloat, _ alpha: CGFloat) {
    let s = NSShadow(); s.shadowBlurRadius = blur; s.shadowOffset = NSSize(width: 0, height: dy)
    s.shadowColor = NSColor(white: 0, alpha: alpha); s.set()
}

// ---- Body: macOS icon grid, 824 px rounded square centred in 1024 ------------------
let body = NSRect(x: 100, y: 100, width: 824, height: 824)
let bodyPath = NSBezierPath(roundedRect: body, xRadius: 186, yRadius: 186)
withState {
    shadow(28, -12, 0.30)
    rgb(0x2346C8).setFill(); bodyPath.fill()
}
withState {
    bodyPath.addClip()
    NSGradient(colors: [rgb(0x4F8DFF), rgb(0x2F5FE8), rgb(0x1B36A8)],
               atLocations: [0, 0.5, 1], colorSpace: .sRGB)!.draw(in: body, angle: -90)
    // soft sheen across the top
    NSGradient(starting: NSColor(white: 1, alpha: 0.18), ending: NSColor(white: 1, alpha: 0))!
        .draw(in: NSRect(x: 100, y: 600, width: 824, height: 324), angle: -90)
}

// ---- Geometry ---------------------------------------------------------------------
let cx: CGFloat = 512
let slider = NSPoint(x: cx, y: 430)            // where the two sides meet
let topL = NSPoint(x: 214, y: 960), topR = NSPoint(x: 810, y: 960)
let ctrlL = NSPoint(x: 430, y: 680), ctrlR = NSPoint(x: 594, y: 680)

func cubic(_ p0: NSPoint, _ c: NSPoint, _ p1: NSPoint, _ t: CGFloat) -> (NSPoint, CGVector) {
    // Quadratic bezier p0 -> c -> p1, returned as point and unit tangent.
    let u = 1 - t
    let p = NSPoint(x: u * u * p0.x + 2 * u * t * c.x + t * t * p1.x,
                    y: u * u * p0.y + 2 * u * t * c.y + t * t * p1.y)
    var d = CGVector(dx: 2 * u * (c.x - p0.x) + 2 * t * (p1.x - c.x),
                     dy: 2 * u * (c.y - p0.y) + 2 * t * (p1.y - c.y))
    let l = (d.dx * d.dx + d.dy * d.dy).squareRoot(); d.dx /= l; d.dy /= l
    return (p, d)
}
func quad(_ path: NSBezierPath, _ c: NSPoint, _ p1: NSPoint, from p0: NSPoint) {
    path.curve(to: p1, controlPoint1: NSPoint(x: p0.x + 2 / 3 * (c.x - p0.x), y: p0.y + 2 / 3 * (c.y - p0.y)),
               controlPoint2: NSPoint(x: p1.x + 2 / 3 * (c.x - p1.x), y: p1.y + 2 / 3 * (c.y - p1.y)))
}
let opening = NSBezierPath()
opening.move(to: slider); quad(opening, ctrlL, topL, from: slider)
opening.line(to: topR); quad(opening, ctrlR, slider, from: topR); opening.close()

func edge(_ end: NSPoint, _ ctrl: NSPoint) -> NSBezierPath {
    let p = NSBezierPath(); p.move(to: slider); quad(p, ctrl, end, from: slider); return p
}

withState {
    bodyPath.addClip()

    // ---- Zipper tapes (darker fabric under the teeth) -----------------------------
    rgb(0x162C86).setStroke()
    for e in [edge(topL, ctrlL), edge(topR, ctrlR)] { e.lineWidth = 92; e.lineCapStyle = .round; e.stroke() }
    let lowerTape = NSBezierPath(); lowerTape.move(to: NSPoint(x: cx, y: slider.y)); lowerTape.line(to: NSPoint(x: cx, y: 60))
    lowerTape.lineWidth = 92; lowerTape.stroke()

    // ---- Inside of the pouch: warm light and files ------------------------------
    withState {
        opening.addClip()
        NSGradient(colors: [rgb(0xFFF8E1), rgb(0xFFD36B), rgb(0xF29A2E)],
                   atLocations: [0, 0.55, 1], colorSpace: .sRGB)!
            .draw(fromCenter: NSPoint(x: cx, y: 900), radius: 0, toCenter: NSPoint(x: cx, y: 860), radius: 520, options: [])
        // two file cards rising out of the opening
        for (dx, angle, tint) in [(-92.0, 11.0, 0xFFFFFF), (96.0, -10.0, 0xF4F8FF)] as [(CGFloat, CGFloat, UInt32)] {
            withState {
                let t = NSAffineTransform(); t.translateX(by: cx + dx, yBy: 790); t.rotate(byDegrees: angle); t.concat()
                shadow(18, -6, 0.25)
                let card = NSBezierPath(roundedRect: NSRect(x: -95, y: -140, width: 190, height: 260), xRadius: 22, yRadius: 22)
                rgb(tint).setFill(); card.fill()
                NSShadow().set()
                rgb(0x9DB4E8).setFill()
                for i in 0..<4 {
                    let w: CGFloat = i == 3 ? 80 : 130
                    NSBezierPath(roundedRect: NSRect(x: -65, y: 60 - CGFloat(i) * 34, width: w, height: 14), xRadius: 7, yRadius: 7).fill()
                }
            }
        }
        // inner shadow along the opening edges
        withState {
            shadow(30, 0, 0.55)
            rgb(0x10205E).setStroke()
            for e in [edge(topL, ctrlL), edge(topR, ctrlR)] { e.lineWidth = 16; e.stroke() }
        }
    }

    // ---- Teeth ----------------------------------------------------------------------
    let toothW: CGFloat = 40, toothH: CGFloat = 22
    func tooth(at p: NSPoint, angle: CGFloat) {
        withState {
            let t = NSAffineTransform(); t.translateX(by: p.x, yBy: p.y); t.rotate(byRadians: angle); t.concat()
            let r = NSRect(x: -toothW / 2, y: -toothH / 2, width: toothW, height: toothH)
            let path = NSBezierPath(roundedRect: r, xRadius: 7, yRadius: 7)
            withState { shadow(4, -2, 0.35); rgb(0xC9D0DC).setFill(); path.fill() }
            NSGradient(colors: [rgb(0xFFFFFF), rgb(0xDDE2EA), rgb(0x9AA4B5)], atLocations: [0, 0.45, 1],
                       colorSpace: .sRGB)!.draw(in: path, angle: -90)
        }
    }
    // closed run below the slider: interlocking left/right teeth
    var y = slider.y - 40, left = true
    while y > 60 {
        tooth(at: NSPoint(x: cx + (left ? -13 : 13), y: y), angle: 0)
        y -= 24; left.toggle()
    }
    // open runs along each edge, teeth pointing into the opening
    for (end, ctrl, sign) in [(topL, ctrlL, CGFloat(1)), (topR, ctrlR, CGFloat(-1))] {
        var t: CGFloat = 0.07
        while t < 1 {
            let (p, d) = cubic(slider, ctrl, end, t)
            // normal pointing toward the opening (inside)
            let n = CGVector(dx: d.dy * sign, dy: -d.dx * sign)
            let q = NSPoint(x: p.x + n.dx * 4, y: p.y + n.dy * 4)
            tooth(at: q, angle: atan2(n.dy, n.dx))
            t += 0.072
        }
    }

    // ---- Slider and pull tab ---------------------------------------------------------
    let metal = NSGradient(colors: [rgb(0xFFFFFF), rgb(0xD5DBE5), rgb(0x8E99AC), rgb(0xC7CED9)],
                           atLocations: [0, 0.35, 0.75, 1], colorSpace: .sRGB)!
    let sliderBody = NSBezierPath()
    sliderBody.move(to: NSPoint(x: cx - 62, y: slider.y + 34))
    sliderBody.line(to: NSPoint(x: cx + 62, y: slider.y + 34))
    sliderBody.curve(to: NSPoint(x: cx + 40, y: slider.y - 96), controlPoint1: NSPoint(x: cx + 66, y: slider.y - 20),
                     controlPoint2: NSPoint(x: cx + 48, y: slider.y - 70))
    sliderBody.line(to: NSPoint(x: cx - 40, y: slider.y - 96))
    sliderBody.curve(to: NSPoint(x: cx - 62, y: slider.y + 34), controlPoint1: NSPoint(x: cx - 48, y: slider.y - 70),
                     controlPoint2: NSPoint(x: cx - 66, y: slider.y - 20))
    sliderBody.close()
    withState { shadow(16, -8, 0.45); rgb(0xB8C0CC).setFill(); sliderBody.fill() }
    metal.draw(in: sliderBody, angle: 0)
    rgb(0x6B778C, 0.6).setStroke(); sliderBody.lineWidth = 3; sliderBody.stroke()

    // pull tab, hanging from the slider and tilted slightly
    withState {
        let t = NSAffineTransform(); t.translateX(by: cx, yBy: slider.y - 70); t.rotate(byDegrees: 7); t.concat()
        let tab = NSBezierPath(roundedRect: NSRect(x: -44, y: -250, width: 88, height: 250), xRadius: 44, yRadius: 44)
        let hole = NSBezierPath(roundedRect: NSRect(x: -18, y: -205, width: 36, height: 120), xRadius: 18, yRadius: 18)
        let shape = NSBezierPath(); shape.append(tab); shape.append(hole.reversed); shape.windingRule = .evenOdd
        withState { shadow(22, -14, 0.5); rgb(0xB8C0CC).setFill(); shape.fill() }
        withState { shape.addClip(); metal.draw(in: tab, angle: 0) }
        rgb(0x6B778C, 0.7).setStroke(); shape.lineWidth = 3; shape.stroke()
        // pivot
        let pin = NSBezierPath(ovalIn: NSRect(x: -16, y: -16, width: 32, height: 32))
        rgb(0x7D889C).setFill(); pin.fill()
    }
}

// thin light rim
withState {
    let rim = NSBezierPath(roundedRect: body.insetBy(dx: 1.5, dy: 1.5), xRadius: 185, yRadius: 185)
    NSColor(white: 1, alpha: 0.22).setStroke(); rim.lineWidth = 3; rim.stroke()
}

NSGraphicsContext.restoreGraphicsState()
try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: out))
