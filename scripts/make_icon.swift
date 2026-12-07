// Draws the MacExtract app icon (a compressed box with an arrow) at 1024 px.
// Usage: swift scripts/make_icon.swift out.png
import AppKit

let size: CGFloat = 1024
let out = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "icon.png"

let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(size), pixelsHigh: Int(size),
                           bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                           colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)

// Rounded-square background (Big Sur grid: 824 px body centred in 1024).
let body = NSRect(x: 100, y: 100, width: 824, height: 824)
let bg = NSBezierPath(roundedRect: body, xRadius: 185, yRadius: 185)
NSGradient(starting: NSColor(calibratedRed: 0.22, green: 0.47, blue: 0.96, alpha: 1),
           ending: NSColor(calibratedRed: 0.10, green: 0.24, blue: 0.62, alpha: 1))!.draw(in: bg, angle: -90)

// Box.
let box = NSRect(x: 262, y: 250, width: 500, height: 400)
let boxPath = NSBezierPath(roundedRect: box, xRadius: 44, yRadius: 44)
NSColor(calibratedRed: 0.98, green: 0.80, blue: 0.42, alpha: 1).setFill()
boxPath.fill()
// Lid.
let lid = NSRect(x: 232, y: 610, width: 560, height: 110)
let lidPath = NSBezierPath(roundedRect: lid, xRadius: 36, yRadius: 36)
NSColor(calibratedRed: 1.0, green: 0.88, blue: 0.55, alpha: 1).setFill()
lidPath.fill()
// Zipper teeth down the middle.
NSColor(calibratedRed: 0.45, green: 0.32, blue: 0.12, alpha: 1).setFill()
var y: CGFloat = 290
var left = true
while y < 690 {
    let x: CGFloat = left ? 484 : 512
    NSBezierPath(roundedRect: NSRect(x: x, y: y, width: 28, height: 22), xRadius: 6, yRadius: 6).fill()
    y += 30
    left.toggle()
}
// Down arrow badge.
let badge = NSRect(x: 590, y: 170, width: 230, height: 230)
NSColor.white.setFill()
NSBezierPath(ovalIn: badge).fill()
let arrow = NSBezierPath()
arrow.move(to: NSPoint(x: 680, y: 350)); arrow.line(to: NSPoint(x: 730, y: 350))
arrow.line(to: NSPoint(x: 730, y: 275)); arrow.line(to: NSPoint(x: 770, y: 275))
arrow.line(to: NSPoint(x: 705, y: 205)); arrow.line(to: NSPoint(x: 640, y: 275))
arrow.line(to: NSPoint(x: 680, y: 275)); arrow.close()
NSColor(calibratedRed: 0.16, green: 0.36, blue: 0.85, alpha: 1).setFill()
arrow.fill()

NSGraphicsContext.restoreGraphicsState()
try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: out))
