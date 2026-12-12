Question: With the Mac's screen locked, does a Switchboard test instance write a non-blank PNG of its own window through `Context::request_screenshot`?
Answer: Yes: locked with the display asleep it wrote real frames (900x568 about 0.2 to 0.3 s after the request), but a request during the 1.5 s window-size hold gave a 3440x1288 picture with the content in one corner and the rest transparent, and a minimized window gave no frame at all.

# A screenshot drawn by the app (issue #527)

Measured 2026-12-12 on macOS 27.2.1 (26B131), Apple M5 Pro, one 3440x1440
display at 1x, egui/eframe 0.37.0, debug build of commit `86224cfe` plus
`spike.patch`. `IOConsoleLocked = Yes` before and after every run, and
`system_profiler` reported `Display Asleep: Yes`.

The patch adds a `screenshot <file>` script line, one request (from
`App::logic` or `App::ui`), a PNG writer and `SPIKE` lines on stderr. It
is throwaway code, not a design.

## Commands

```sh
git apply spike.patch            # in a copy of the tree at 86224cfe
cargo build --locked --bin switchboard --bin switchboard-hook
./run.sh <dir with the two binaries> <short out dir>
```

`run.sh` sets `SWITCHBOARD_DATA_DIR`, `SWITCHBOARD_TMUX_SOCKET`,
`SWITCHBOARD_CONTROLLER=/dev/cu.none`, `SWITCHBOARD_REMOTE_PORT=0`, and
also `DISPATCH_DATA_DIR` to an empty folder (without it the instance uses
the real Dispatch data directory). It kills the app and the tmux server
and removes the data folders after each run.

## Results (full lines in `output.txt`)

| Run | Request | Window | Result |
| --- | --- | --- | --- |
| logic-now, ui-now | at launch, `window-size 900 600` | normal | 3440x1288, alpha 0..255, about 0.9 s |
| logic-3s, ui-3s | after 3 s | normal | 900x568, alpha 255, 0.2 to 0.3 s, 3 or 4 UI passes later |
| nosize-now, nosize-3s | at launch / 3 s, no `window-size` | normal | 3440x1288, alpha 255, both the same size |
| invisible-logic | after 2 s, from `logic` | `Visible(false)` | 900x568, alpha 255 |
| minimized-logic | after 2 s, from `logic` | `Minimized(true)` | no frame in 12 s, no file |
| minimized-ui | from `ui` | `Minimized(true)` | `ui` never ran again, so no request was made |

Surface format in every run: `Bgra8Unorm`. `logic` kept running while
minimized (97 passes), so a timeout checked there fires.

Pictures: `settled-900x568.png` (logic-3s), `at-launch.png` (ui-now).
Both hold only the test instance's empty window; neither has a title bar
(`window-size` sets the outer height 600, the picture is 568).

The patch sent one request and nothing else. The missing frame when
minimized comes from that: egui-wgpu delivers a capture only when a
later paint submits to the GPU queue. With
`ViewportCommand::RequestPaintWhileHidden` sent on every pass while the
reply is awaited (`src/screenshot.rs`), a minimized window wrote a
900x568 picture with the screen locked, minimized at launch or after 2 s.

## Recommendation

- Use `request_screenshot`; no grant, screen or second process is needed.
- Do not send the request until the launch hold is over (`HOLD_AT_LAUNCH`,
  1.5 s) when `window-size` or a saved frame applies. A capture at the
  first frame is wrong and reports success.
- Run the timeout from `App::logic`, not `ui`: a minimized window runs no
  `ui` pass. Ten seconds is well above the 1 s seen.
- Write with `Color32::to_srgba_unmultiplied` and `image::save_buffer`.

## Not measured

An unlocked screen, an app hidden with Cmd+H, a minimized window on an
unlocked screen, a 2x display, a bundled `.app`, a release build.
