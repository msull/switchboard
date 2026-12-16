Question: Do the turns that did not change move or re-wrap on the frames where a changed transcript lands?
Answer: They never re-wrap; scrolled up they do not move at all, and at the end they stay put on the landing frame and shift up together on the next, which the app schedules as much as a second later.

`run.sh` patches the meta row as it was before the change for issue 639, so run it on a tree from before that change.

# Landing frames

Copies the committed tree, takes "Updating…" out of the meta row (so
the held read cannot move anything), appends `landing.rs` to
`tests/ui.rs`, and lands four changes (a tool call added; the answer
moved into the activity; new prose with a path link; a new turn) at 760
and 1200 wide, at the end and scrolled up, activity folded and open.
Each frame compares the prompt and answer rects of turns 1 to 11 with
those before the read.

```sh
./run.sh <repo root> <work dir>
```

Every line of all cases had `n 22/22 resized 0` (no width, height or
left edge changed). Held read: `dy [0.0]` everywhere. Scrolled up:
`dy [0.0]` on every frame. At the end, frame 1 is `dy [0.0]` and frames
2 to 5 hold one final shift:

| Change | Folded: frame 1, then 2 to 5 | Open: frame 1, then 2 to 5 |
|---|---|---|
| tool call | 0, 0 | 0, -30 |
| answer to activity | 0, -111 | 0, -111 |
| prose with link | 0, -42 | 0, -42 |
| new turn | 0, -211 | 0, -211 |

`spike_landing_repaint` (same file) reads egui's repaint request:

```
frame1 n 22/22 resized 0 dy [0.0] next repaint in 1s
frame2 n 22/22 resized 0 dy [-120.0] next repaint in 1s
frame3 n 22/22 resized 0 dy [-120.0] next repaint in 1s
```

The cause: egui 0.37.0 `containers/scroll_area.rs:1409` moves a
stuck-to-end offset after the content is drawn and requests no repaint;
`src/app.rs` stops asking for 50 ms frames once no read is running.

Not covered: a side pane, content that gets shorter, a real window.

## Recommendation

Request a repaint when a read lands (`ctx.request_repaint()`), so the
scroll to the new end follows on the next frame.
