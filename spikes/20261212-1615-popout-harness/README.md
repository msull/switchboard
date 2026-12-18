Question: Can `egui_kittest` 0.37 draw a session pop-out's window, so that a test can find its labels, click it, drag a bar in it and send it a chord?
Answer: Yes as an `egui::Window` embedded in the root viewport, not as a second viewport, so per-window input, ids and zoom are not exercised and the main window takes a shared chord first.

# Pop-out in the test harness

A throwaway crate: one app with a main `CentralPanel` and one
`show_viewport_immediate` window of inner size 1100x780 holding a
`CentralPanel`, a drag bar and a button. Versions as in the tree's
`Cargo.lock` (egui and egui_kittest 0.37.0).

## Command

```sh
./run.sh   # cargo test --offline -- --nocapture, target under $TMPDIR
```

## Output

```
harness [1600.0, 1000.0]: embed_viewports=true class=EmbeddedWindow child_viewport_is_root=true page=1070x716
  main label [[16.0 16.0] - [76.1 31.0]]
  child button [[31.0 65.0] - [76.8 85.0]]
  clicked=true dragged=281.09375 drag_stops=1 window_moved=false
  main_takes=false: main_took_chord=false child_took_chord=true
harness [1600.0, 1000.0]: ... page=1070x716
  clicked=true dragged=281.09375 drag_stops=1 window_moved=false
  main_takes=true: main_took_chord=true child_took_chord=false
harness [800.0, 600.0]: ... page=760x526
  clicked=true dragged=281.09375 drag_stops=1 window_moved=false
  main_takes=false: main_took_chord=false child_took_chord=true
```

(`dragged` sums `drag_delta` over passes and is not the pointer's travel;
it only shows the drag reached the bar.)

## Recommendation

Test the pop-out's content in `tests/ui.rs` as
`pop_out_moves_the_session_page_into_its_own_window` does, with the
harness at least 1600x1000. Keep the main window on a view that takes no
pane chord while testing the window's chords. The window covers part of
the main page, so assert that the main window stayed put on the core's
view, not by clicking under the window. Nothing here shows that two real
windows stay apart.
