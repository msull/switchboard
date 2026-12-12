Question: On macOS 27.2.1, what do a winit 0.30 window's outer and inner rects and egui 0.37's `InnerSize` command do for a resize below the minimum, over the display, sent twice in a frame, or beside a zoom change?
Answer: The title bar is 32 native points and the widths are equal (also at zoom 1.5), rects exist on frame 1, a resize shows one frame later with the top-left kept, a size below the 600x400 minimum is applied, height is cut to the screen but width is not, the last of two commands wins, and a command is converted with the zoom in force during the frame that sent it.

# Window size commands

Host: macOS 27.2.1 (26B131), one 1x display (3440 x 1440), eframe 0.37.0,
winit 0.30.13, binary linked against SDK 27.2. The window is built as
`src/main.rs` builds the main one (minimum inner 600x400, transparent,
`Transparent(false)` on frame 1). Not measured: a 2x or notched display,
a macOS before 26.

Run (opens one window for a few seconds, then closes it):

    ./run.sh <target dir outside the tree>

## Output

Rects are egui points times the zoom read in the same frame, `x,y WxH`.

      frame   1: zoom 1 inner 100,132 700x500 outer 100,100 700x532
    frame   1 SEND Transparent(false)
    frame  20 SEND InnerSize 1512x912
      frame  21: zoom 1 inner 100,132 1512x912 outer 100,100 1512x944
    frame  39 contentMinSize 600x400 content view 1512x912
    frame  40 SEND InnerSize 500x300 (below min 600x400)
      frame  41: zoom 1 inner 100,132 500x300 outer 100,100 500x332
    frame  45 contentMinSize 600x400 content view 500x300
    frame  60 SEND OuterPosition 0,0 then InnerSize 4000x3000 (over the display)
      frame  61: zoom 1 inner 0,62 4000x1288 outer 0,30 4000x1320
    frame  80 SEND InnerSize 900x700 then InnerSize 1000x600 in one frame
      frame  81: zoom 1 inner 0,62 1000x600 outer 0,30 1000x632
    frame 100 SEND set_zoom_factor(1.5) and InnerSize(800x500) in one frame
      frame 101: zoom 1.5 inner 0,93 1200x750 outer 0,45 1200x798
      frame 102: zoom 1.5 inner 0,62 800x500 outer 0,30 800x532
    frame 120 SEND InnerSize 800x500 at zoom 1.5
      frame 121: zoom 1.5 inner 0,62 1200x750 outer 0,30 1200x782
    frame 140 SEND Close
        minos 11.0
          sdk 27.2

Frame 101 is the first frame after the zoom change: its rects were taken
at the old zoom and are multiplied here by the new one, so it reads 1.5
times too large. Frame 102 is the window's real size, 800x500: the
command of frame 100 was converted with zoom 1.

## Recommendation

A sender divides native points by `ctx.zoom_factor()` as read in that
frame, as `hold_at_launch` does, and takes the title bar as
`outer_rect - inner_rect`. It cannot rely on the window's minimum size to
reject a small request, nor on macOS to cut a wide one.
