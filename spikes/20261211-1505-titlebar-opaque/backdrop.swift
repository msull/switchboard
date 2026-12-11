// A bright borderless window under everything, so translucency is visible.
import AppKit
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let f = NSScreen.main!.frame
let w = NSWindow(contentRect: f, styleMask: .borderless, backing: .buffered, defer: false)
w.backgroundColor = NSColor(srgbRed: 1, green: 0.9, blue: 0.1, alpha: 1)
w.title = "SpikeBackdrop"
w.level = .normal
w.makeKeyAndOrderFront(nil)
app.run()
