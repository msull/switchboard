Question: On macOS 27.2.1, does `ViewportCommand::Transparent(false)` on the root (or a native `setOpaque`/`setBackgroundColor`) make the title bar opaque while the borderless `with_transparent(true)` caption-style overlay stays transparent, in light and dark, with pop-outs and a live theme switch?
Answer: Yes: the title bar is see-through only while the NSWindow's background is clear (root alpha 0.00); `Transparent(false)` on ROOT (first frame or later) makes it opaque (alpha 1.00), the overlay stays transparent (corner alpha 0.00, box 0.59), pop-outs are opaque today, and a mid-run theme flip recolours the bar; but the bar is the system's title bar colour (255,254,255 light / 51,50,49 dark), never the palette `bg` (243,242,242 / 32,30,29), even when `setBackgroundColor(bg)` is set natively.

# Title bar opacity on macOS 27

Host: macOS 27.2.1 (26B131), 1x display (DELL, 3440 x 1440), system appearance Light.
The spike mimics `src/main.rs`/`src/app.rs`: root `with_transparent(true)`, `clear_color` all zero, opaque `CentralPanel` fill = palette `bg`; an overlay viewport with the promptbox caption's builder flags (`with_decorations(false)`, `with_transparent(true)`, always on top, mouse passthrough); a decorated pop-out whose builder sets no transparency. A yellow borderless window sits under everything. It is not the real caption widget (that is in the promptbox crate).

Build and run (the spike is its own crate with its own `[workspace]`; targets go outside the tree):

    swiftc -O backdrop.swift -o tools/backdrop; swiftc -O windows.swift -o tools/windows; swiftc -O pixel.swift -o tools/pixel
    CARGO_TARGET_DIR=<dir> cargo build
    BIN=<dir>/debug/titlebar-opaque ./run.sh <current|cmd|cmd1|native|native_bg> <light|dark> <outdir>

`run.sh` captures each window with `screencapture -l <id> -o` (the PNG keeps alpha, so a see-through bar reads alpha 0.00) and a region screenshot of the composite. Pixels: root title bar (300,10), root content, pop-out bar and content, caption corner (5,5) and caption box centre (210,70).

## Output (alpha is the fourth number)

    mode       theme  root bar          root content   popout bar        caption corner  caption box
    current    light  0 0 0 a=0.00      243 a=1.00     255 254 255 a=1   a=0.00          a=0.59
    current    dark   0 0 0 a=0.00      38 37 35       56 50 47 a=1      a=0.00          a=0.59
    cmd        light  255 254 255 a=1   243 a=1.00     255 254 255       a=0.00          a=0.59
    cmd        dark   51 50 49 a=1      38 37 35       56 50 47          a=0.00          a=0.59
    native     light  255 254 255 a=1   243            255 254 255       a=0.00          a=0.59
    native     dark   51 50 49 a=1      38 37 35       56 50 47          a=0.00          a=0.59
    native_bg  light  255 254 255 a=1   243            255 254 255       a=0.00          a=0.59
    native_bg  dark   51 50 49 a=1      38 37 35       56 50 47          a=0.00          a=0.59
    cmd1 (command on frame 1) light: bar 255 254 255 a=1, caption a=0.00 / 0.59
    cmd + theme flip at frame 25: light->dark bar 51 50 49 a=1; dark->light bar 255 254 255 a=1; overlay unchanged

`cmd` = `Transparent(false)` to ROOT on frame 3; `native` = `setOpaque(true)` + `setBackgroundColor(sRGB palette bg)` via the raw handle; `native_bg` = only `setBackgroundColor(palette bg)`, window stays non-opaque.

Region screenshots (the composite over yellow) are kept on the ticket, not in the repo. The real unchanged Switchboard app, same machine, alpha at its title bar rows 5 and 20 was 0.00 and the yellow showed through: the screenshot `real-app-unchanged-27.2.1-light.png` on the ticket.

## Recommendation

Send `ViewportCommand::Transparent(false)` to ROOT once, from the first frame; no native code and no OS gate is needed. The root flag in `native_options` stays, since it sets the surface's alpha mode for the overlays. The bar takes the system title bar colour and follows the theme preference live. Matching `bg` exactly would need a full-size content view, which is out of scope.
