// pixel <png> <x> <y> (device px, origin top-left): prints r g b a of the pixel.
import AppKit
let a = CommandLine.arguments
let rep = NSBitmapImageRep(data: try! Data(contentsOf: URL(fileURLWithPath: a[1])))!
let c = rep.colorAt(x: Int(a[2])!, y: Int(a[3])!)!.usingColorSpace(.sRGB)!
print(Int(c.redComponent*255), Int(c.greenComponent*255), Int(c.blueComponent*255), String(format: "a=%.2f", c.alphaComponent), "size", rep.pixelsWide, rep.pixelsHigh)
