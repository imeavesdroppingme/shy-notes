// Derive Shy notes icons from the opaque master (assets/icon-src/icon-original-opaque.png):
//   swift scripts/make-icons.swift <src.png> <out.png> <size> <app|crop|template>
//   app      → transparent 1024 source for `pnpm tauri icon` (824px tile, macOS grid)
//   crop     → tile cropped edge to edge (title bar, Windows/Linux tray)
//   template → black + alpha macOS menu-bar template
// See assets/icon-src/README.md for the full regeneration steps.

import Foundation
import CoreGraphics
import ImageIO
import UniformTypeIdentifiers

let args = CommandLine.arguments
let src = CGImageSourceCreateWithURL(URL(fileURLWithPath: args[1]) as CFURL, nil)!
let img = CGImageSourceCreateImageAtIndex(src, 0, nil)!
let w = img.width, h = img.height
var px = [UInt8](repeating: 0, count: w * h * 4)
let cs = CGColorSpaceCreateDeviceRGB()
let ctx = CGContext(data: &px, width: w, height: h, bitsPerComponent: 8, bytesPerRow: w * 4,
                    space: cs, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
ctx.draw(img, in: CGRect(x: 0, y: 0, width: w, height: h))

// Background colour = top-left pixel. Flood-fill from the edges over near-background pixels.
let br = Int(px[0]), bg = Int(px[1]), bb = Int(px[2])
func diff(_ i: Int) -> Int { abs(Int(px[i]) - br) + abs(Int(px[i+1]) - bg) + abs(Int(px[i+2]) - bb) }
var outside = [Bool](repeating: false, count: w * h)
var stack: [Int] = []
for x in 0..<w { stack.append(x); stack.append((h-1)*w + x) }
for y in 0..<h { stack.append(y*w); stack.append(y*w + w-1) }
while let p = stack.popLast() {
    if outside[p] || diff(p*4) > 30 { continue }
    outside[p] = true
    let x = p % w, y = p / w
    if x > 0 { stack.append(p-1) }; if x < w-1 { stack.append(p+1) }
    if y > 0 { stack.append(p-w) }; if y < h-1 { stack.append(p+w) }
}
// Clear outside; soften the 1px antialias ring next to it by un-blending the background.
var minX = w, minY = h, maxX = 0, maxY = 0
for p in 0..<(w*h) {
    let i = p*4
    if outside[p] { px[i] = 0; px[i+1] = 0; px[i+2] = 0; px[i+3] = 0; continue }
    let x = p % w, y = p / w
    minX = min(minX, x); maxX = max(maxX, x); minY = min(minY, y); maxY = max(maxY, y)
    let edge = (x > 0 && outside[p-1]) || (x < w-1 && outside[p+1]) || (y > 0 && outside[p-w]) || (y < h-1 && outside[p+w])
    if edge {
        // Distance from background in colour space → coverage estimate.
        let a = min(1.0, Double(diff(i)) / 160.0)
        for c in 0..<3 {
            let bgc = Double([br, bg, bb][c])
            let fg = a > 0 ? (Double(px[i+c]) - bgc * (1 - a)) / a : 0
            px[i+c] = UInt8(max(0, min(255, fg * a)))  // premultiplied
        }
        px[i+3] = UInt8(a * 255)
    }
}
let full = ctx.makeImage()!
let side = max(maxX - minX, maxY - minY) + 1
let crop = full.cropping(to: CGRect(x: minX, y: minY, width: side, height: side))!
let mode = args[4]
let out = Int(args[3])!
let octx = CGContext(data: nil, width: out, height: out, bitsPerComponent: 8, bytesPerRow: 0,
                     space: cs, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
octx.interpolationQuality = .high
if mode == "app" {
    // macOS app-icon grid: 824px tile centred on a 1024 canvas.
    let t = Double(out) * 824.0 / 1024.0
    let o = (Double(out) - t) / 2
    octx.draw(crop, in: CGRect(x: o, y: o, width: t, height: t))
} else {
    octx.draw(crop, in: CGRect(x: 0, y: 0, width: out, height: out))
}
var result = octx.makeImage()!
if mode == "template" {
    // Monochrome menu-bar template: bright strokes (rings, border) → opaque black,
    // dark tile fill → transparent. macOS tints it for light/dark menu bars.
    var q = [UInt8](repeating: 0, count: out * out * 4)
    let tctx = CGContext(data: &q, width: out, height: out, bitsPerComponent: 8, bytesPerRow: out * 4,
                         space: cs, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    tctx.draw(result, in: CGRect(x: 0, y: 0, width: out, height: out))
    for i in stride(from: 0, to: q.count, by: 4) {
        let a = Double(q[i+3]) / 255
        if a == 0 { continue }
        let r = Double(q[i]) / a, g = Double(q[i+1]) / a, b = Double(q[i+2]) / a
        let mx = max(r, max(g, b))
        let cov = min(1, max(0, (mx - 70) / 90)) * a
        q[i] = 0; q[i+1] = 0; q[i+2] = 0; q[i+3] = UInt8(cov * 255)
    }
    result = tctx.makeImage()!
}
let dst = CGImageDestinationCreateWithURL(URL(fileURLWithPath: args[2]) as CFURL, UTType.png.identifier as CFString, 1, nil)!
CGImageDestinationAddImage(dst, result, nil)
CGImageDestinationFinalize(dst)
print("\(mode) \(out)px from tile \(minX),\(minY) side=\(side)")
